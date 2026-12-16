//! Media session management.
//!
//! The `MediaSession` struct orchestrates the complete audio pipeline:
//! microphone capture → encoding → RTP transmission → reception → decoding → speaker playback.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};
use tokio::net::UdpSocket;

use crate::audio_proc::VoiceProcessor;
#[cfg(feature = "device")]
use crate::audio_tap::{AudioTap, AudioTapReceiver, AudioTapSource};
use crate::codec::CodecType;
#[cfg(feature = "device")]
use crate::codec::{AudioDecoder, AudioEncoder, create_decoder, create_encoder};
use crate::error::{Error, Result};
use crate::ports::RtpSockets;
use crate::recorder::{CallRecorder, RecorderHandle};
#[cfg(feature = "device")]
use crate::resample::{StreamResampler, f32_to_i16, i16_to_f32, resample_linear};
use crate::rtp::RtpHeader;
#[cfg(feature = "device")]
use crate::rtp::RtpView;
use crate::rtp::{RtpCounters, RtpStats, build_rtcp_rr_with_timing, build_rtcp_sr};
#[cfg(feature = "device")]
use crate::tone::ToneConsumer;
use crate::tone::{ToneInjector, ToneSpec};

#[cfg(feature = "srtp")]
use crate::srtp::SrtpContext;
// Shared internal constructors take None on plain RTP builds. An
// uninhabited type keeps a crypto context impossible in those builds.
#[cfg(not(feature = "srtp"))]
type SrtpContext = std::convert::Infallible;

#[cfg(feature = "device")]
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

type SharedSrtp = Arc<std::sync::Mutex<SrtpContext>>;

/// Keep the plain path explicit. Once a context was supplied, failure to
/// lock or protect must discard the packet, including DTMF and RTCP.
#[cfg(feature = "srtp")]
fn protect_for_send(
    context: Option<&SharedSrtp>,
    packet: Vec<u8>,
    protect: fn(&mut SrtpContext, Vec<u8>) -> Result<Vec<u8>>,
) -> Option<Vec<u8>> {
    let Some(context) = context else {
        return Some(packet);
    };
    let mut context = context.lock().ok()?;
    protect(&mut context, packet).ok()
}

#[cfg(feature = "srtp")]
fn seal_rtp(ctx: &mut SrtpContext, mut packet: Vec<u8>) -> Result<Vec<u8>> {
    ctx.protect_rtp_in_place(&mut packet)?;
    Ok(packet)
}

#[cfg(feature = "srtp")]
fn seal_rtcp(ctx: &mut SrtpContext, packet: Vec<u8>) -> Result<Vec<u8>> {
    ctx.protect_rtcp(&packet)
}

/// A complete RTP media session with bidirectional audio.
///
/// Manages:
/// - Audio capture from microphone
/// - Encoding with the configured codec
/// - RTP packet transmission
/// - RTP packet reception
/// - Decoding and playback to speaker
/// - RTCP statistics reporting
/// - Optional call recording
pub struct MediaSession {
    muted: Arc<AtomicBool>,
    running: Arc<AtomicBool>,
    counters: RtpCounters,
    codec: CodecType,
    learned_remote: Arc<std::sync::Mutex<Option<SocketAddr>>>,
    rtp_socket: Arc<UdpSocket>,
    ssrc: u32,
    remote_addr: SocketAddr,
    /// The outbound RTP sequence number and timestamp, shared with the audio
    /// TX thread. DTMF reads them so its packets continue the same stream
    /// rather than jumping to a random sequence inside the audio SSRC.
    tx_seq: Arc<AtomicU16>,
    tx_ts: Arc<AtomicU32>,
    /// The TX SRTP context, kept so DTMF can be encrypted. Without it every
    /// digit went out in the clear on an SDES call and the far end dropped it.
    #[cfg(feature = "srtp")]
    tx_srtp: Option<SharedSrtp>,
    /// The telephone-event payload type to send DTMF on (RFC 4733). 101 is the
    /// near-universal default; `set_dtmf_payload_type` overrides it with the
    /// value negotiated from the peer's SDP.
    dtmf_payload_type: std::sync::atomic::AtomicU8,
    /// The clock rate of the negotiated telephone-event payload (RFC 4733).
    /// Event durations and timestamps are in these units. 8000 is the
    /// classic value; a peer that pairs Opus with `telephone-event/48000`
    /// expects durations six times larger.
    dtmf_clock_rate: AtomicU32,
    /// The payload type outgoing audio is sent on. Starts as the codec's
    /// conventional number and is overridden by `set_audio_payload_type`
    /// when the peer carries a dynamic codec on a different one.
    tx_payload_type: Arc<std::sync::atomic::AtomicU8>,
    recorder: Arc<std::sync::Mutex<Option<CallRecorder>>>,
    tx_recorder_handle: Arc<std::sync::Mutex<Option<RecorderHandle>>>,
    rx_recorder_handle: Arc<std::sync::Mutex<Option<RecorderHandle>>>,
    /// Conference mode flag - when enabled, audio from this session
    /// participates in multi-party mixing
    conference_mode: Arc<AtomicBool>,
    /// Current microphone audio level (RMS, stored as f32 bits in AtomicU32)
    tx_level: Arc<AtomicU32>,
    /// Current speaker audio level (RMS, stored as f32 bits in AtomicU32)
    rx_level: Arc<AtomicU32>,
    /// Echo cancellation and noise suppression, shared by the TX and RX threads.
    /// Disabled unless the host called `audio_proc::set_default_config` and the
    /// crate was built with the `audio-proc` feature.
    voice: Arc<VoiceProcessor>,
    /// Discontinuous transmission, read by the TX thread before each packet.
    dtx: Arc<AtomicBool>,
    /// The tone played into the call, if any. The outgoing stream (microphone
    /// callback and keepalive) and the local playout each follow it with a
    /// consumer of their own.
    tone: Arc<ToneInjector>,
    /// Live audio taps, one per source. Published to by the RX and TX threads.
    #[cfg(feature = "device")]
    tap_remote: Arc<AudioTap>,
    #[cfg(feature = "device")]
    tap_mic: Arc<AudioTap>,
    #[cfg(feature = "device")]
    capture_filter: Arc<crate::audio_proc::FilterSlot>,
    #[cfg(feature = "device")]
    render_filter: Arc<crate::audio_proc::FilterSlot>,
}

impl MediaSession {
    /// Allocate an available RTP port pair by letting the OS choose.
    ///
    /// Binds to port 0 to get an OS-assigned port, then verifies the adjacent
    /// RTCP port (RTP+1) is also available. Returns the RTP port number.
    ///
    /// This is the recommended way to get a port before building SDP, as it
    /// guarantees the port is available at allocation time.
    ///
    /// # Example
    /// ```ignore
    /// let rtp_port = MediaSession::allocate_port().await?;
    /// // Use rtp_port in SDP...
    /// // Later, start the session with that port
    /// let session = MediaSession::start(rtp_port, remote, codec).await?;
    /// ```
    pub async fn allocate_port() -> Result<u16> {
        // The sockets are dropped here, so the port is free again until
        // `start()` binds it: anything else can take it in between. Prefer
        // `RtpSockets::allocate()` and the `start_on_sockets*` functions,
        // which hold the port the whole time.
        Ok(RtpSockets::allocate().await?.port())
    }

    /// Start a media session with the specified codec.
    ///
    /// # Arguments
    /// * `local_rtp_port` - Local UDP port for RTP (use 0 for OS-assigned, or
    ///   use a port from `allocate_port()` for guaranteed availability)
    /// * `remote_addr` - Remote RTP endpoint address
    /// * `codec_type` - Audio codec to use
    pub async fn start(
        local_rtp_port: u16,
        remote_addr: SocketAddr,
        codec_type: CodecType,
    ) -> Result<Self> {
        Self::start_internal(
            local_rtp_port,
            remote_addr,
            codec_type,
            None,
            None,
            None,
            None,
            crate::audio_proc::default_config(),
        )
        .await
    }

    /// Start a media session with its own voice processing configuration,
    /// rather than the process-wide default from
    /// [`crate::audio_proc::set_default_config`].
    ///
    /// For a process running several calls that must not share or reset each
    /// other's echo canceller settings.
    pub async fn start_with(
        local_rtp_port: u16,
        remote_addr: SocketAddr,
        codec_type: CodecType,
        voice: crate::audio_proc::VoiceProcessorConfig,
    ) -> Result<Self> {
        Self::start_internal(
            local_rtp_port,
            remote_addr,
            codec_type,
            None,
            None,
            None,
            None,
            voice,
        )
        .await
    }

    /// Start a media session with specific audio devices.
    ///
    /// Pass device names (from `list_all_devices()`) to route audio to specific
    /// input/output devices. Pass `None` for either to use the system default.
    pub async fn start_with_devices(
        local_rtp_port: u16,
        remote_addr: SocketAddr,
        codec_type: CodecType,
        input_device: Option<String>,
        output_device: Option<String>,
    ) -> Result<Self> {
        Self::start_internal(
            local_rtp_port,
            remote_addr,
            codec_type,
            None,
            None,
            input_device,
            output_device,
            crate::audio_proc::default_config(),
        )
        .await
    }

    /// Start a media session with SRTP encryption (single key for both directions).
    ///
    /// Note: For SDES key exchange where each party has their own key, use
    /// `start_with_srtp_keys` instead.
    #[cfg(feature = "srtp")]
    pub async fn start_with_srtp(
        local_rtp_port: u16,
        remote_addr: SocketAddr,
        codec_type: CodecType,
        srtp_ctx: SrtpContext,
    ) -> Result<Self> {
        Self::start_internal(
            local_rtp_port,
            remote_addr,
            codec_type,
            Some(srtp_ctx),
            None,
            None,
            None,
            crate::audio_proc::default_config(),
        )
        .await
    }

    /// Start a media session with SRTP using separate keys for TX and RX.
    ///
    /// In SDES key exchange (RFC 4568), each party generates their own key:
    /// - `tx_srtp_ctx`: Our key (from our SDP offer) for encrypting outgoing packets
    /// - `rx_srtp_ctx`: Their key (from their SDP answer) for decrypting incoming packets
    #[cfg(feature = "srtp")]
    pub async fn start_with_srtp_keys(
        local_rtp_port: u16,
        remote_addr: SocketAddr,
        codec_type: CodecType,
        tx_srtp_ctx: SrtpContext,
        rx_srtp_ctx: SrtpContext,
    ) -> Result<Self> {
        Self::start_internal(
            local_rtp_port,
            remote_addr,
            codec_type,
            Some(tx_srtp_ctx),
            Some(rx_srtp_ctx),
            None,
            None,
            crate::audio_proc::default_config(),
        )
        .await
    }

    /// Start a media session with SRTP and specific audio devices.
    #[cfg(feature = "srtp")]
    pub async fn start_with_srtp_keys_and_devices(
        local_rtp_port: u16,
        remote_addr: SocketAddr,
        codec_type: CodecType,
        tx_srtp_ctx: SrtpContext,
        rx_srtp_ctx: SrtpContext,
        input_device: Option<String>,
        output_device: Option<String>,
    ) -> Result<Self> {
        Self::start_internal(
            local_rtp_port,
            remote_addr,
            codec_type,
            Some(tx_srtp_ctx),
            Some(rx_srtp_ctx),
            input_device,
            output_device,
            crate::audio_proc::default_config(),
        )
        .await
    }

    /// Start a media session on sockets already bound, taking them over.
    ///
    /// For a port named in an SDP before the session starts: allocate it with
    /// [`RtpSockets::allocate`], put [`RtpSockets::port`] in the SDP, and start
    /// here. The port is never released in between, so nothing else can take
    /// it, as it can between [`MediaSession::allocate_port`] and
    /// [`MediaSession::start`].
    ///
    /// Not `async`, as the port-number functions are: nothing is left to
    /// bind. It must still run inside a Tokio runtime (the sockets already
    /// belong to one), since the session spawns its RTP and RTCP tasks there.
    pub fn start_on_sockets(
        sockets: RtpSockets,
        remote_addr: SocketAddr,
        codec_type: CodecType,
    ) -> Result<Self> {
        Self::start_on_sockets_with_devices(sockets, remote_addr, codec_type, None, None)
    }

    /// [`MediaSession::start_on_sockets`] with specific audio devices, as
    /// [`MediaSession::start_with_devices`].
    pub fn start_on_sockets_with_devices(
        sockets: RtpSockets,
        remote_addr: SocketAddr,
        codec_type: CodecType,
        input_device: Option<String>,
        output_device: Option<String>,
    ) -> Result<Self> {
        Self::start_on(
            sockets,
            remote_addr,
            codec_type,
            None,
            None,
            input_device,
            output_device,
            crate::audio_proc::default_config(),
        )
    }

    /// [`MediaSession::start_on_sockets`] with SRTP and specific audio
    /// devices, as [`MediaSession::start_with_srtp_keys_and_devices`].
    #[cfg(feature = "srtp")]
    pub fn start_on_sockets_with_srtp_keys_and_devices(
        sockets: RtpSockets,
        remote_addr: SocketAddr,
        codec_type: CodecType,
        tx_srtp_ctx: SrtpContext,
        rx_srtp_ctx: SrtpContext,
        input_device: Option<String>,
        output_device: Option<String>,
    ) -> Result<Self> {
        Self::start_on(
            sockets,
            remote_addr,
            codec_type,
            Some(tx_srtp_ctx),
            Some(rx_srtp_ctx),
            input_device,
            output_device,
            crate::audio_proc::default_config(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    async fn start_internal(
        local_rtp_port: u16,
        remote_addr: SocketAddr,
        codec_type: CodecType,
        tx_srtp_ctx: Option<SrtpContext>,
        rx_srtp_ctx: Option<SrtpContext>,
        input_device_name: Option<String>,
        output_device_name: Option<String>,
        voice_config: crate::audio_proc::VoiceProcessorConfig,
    ) -> Result<Self> {
        let sockets = RtpSockets::bind(local_rtp_port).await?;
        Self::start_on(
            sockets,
            remote_addr,
            codec_type,
            tx_srtp_ctx,
            rx_srtp_ctx,
            input_device_name,
            output_device_name,
            voice_config,
        )
    }

    /// Must run inside a Tokio runtime: the RTP and RTCP tasks are spawned on it.
    #[allow(clippy::too_many_arguments)]
    fn start_on(
        sockets: RtpSockets,
        remote_addr: SocketAddr,
        codec_type: CodecType,
        #[allow(unused_variables)] tx_srtp_ctx: Option<SrtpContext>,
        #[allow(unused_variables)] rx_srtp_ctx: Option<SrtpContext>,
        #[allow(unused_variables)] input_device_name: Option<String>,
        #[allow(unused_variables)] output_device_name: Option<String>,
        voice_config: crate::audio_proc::VoiceProcessorConfig,
    ) -> Result<Self> {
        let local_rtp_port = sockets.port();
        let (rtp_socket, rtcp_socket) = sockets.into_parts();
        let rtp_socket = Arc::new(rtp_socket);
        let muted = Arc::new(AtomicBool::new(false));
        let running = Arc::new(AtomicBool::new(true));
        let dtx = Arc::new(AtomicBool::new(false));
        let tone = Arc::new(ToneInjector::new());
        // One position for what is sent, shared by the microphone callback and
        // the keepalive loop, which take turns; one for what is played here.
        #[cfg(feature = "device")]
        let (outgoing_tone, local_tone) = (tone.consumer(), tone.consumer());
        let ssrc: u32 = rand::random();
        let counters = RtpCounters::new(codec_type.name());
        let learned_remote: Arc<std::sync::Mutex<Option<SocketAddr>>> =
            Arc::new(std::sync::Mutex::new(None));

        // Recorder handles (will be populated when recording starts)
        let tx_recorder_handle: Arc<std::sync::Mutex<Option<RecorderHandle>>> =
            Arc::new(std::sync::Mutex::new(None));
        let rx_recorder_handle: Arc<std::sync::Mutex<Option<RecorderHandle>>> =
            Arc::new(std::sync::Mutex::new(None));

        // Audio level meters (RMS stored as f32 bits)
        let tx_level = Arc::new(AtomicU32::new(0));
        let rx_level = Arc::new(AtomicU32::new(0));

        // One voice processor per session, shared by the capture and playback
        // threads — echo cancellation is only possible because both halves
        // report to the same place. Fixed at session start so a settings
        // change mid-call cannot reset the canceller's adapted state.
        let voice = VoiceProcessor::new(voice_config);

        #[cfg(feature = "device")]
        let tap_remote = Arc::new(AudioTap::new());
        #[cfg(feature = "device")]
        let tap_mic = Arc::new(AudioTap::new());
        #[cfg(feature = "device")]
        let capture_filter = Arc::new(crate::audio_proc::FilterSlot::default());
        #[cfg(feature = "device")]
        let render_filter = Arc::new(crate::audio_proc::FilterSlot::default());

        #[cfg(feature = "device")]
        let encoder = create_encoder(codec_type)?;
        #[cfg(feature = "device")]
        let decoder = create_decoder(codec_type)?;

        // SRTP contexts: TX for outgoing (protect), RX for incoming (unprotect)
        // If only tx_srtp_ctx is provided, use it for both directions (symmetric mode)
        #[cfg(feature = "srtp")]
        let (tx_srtp, rx_srtp): (Option<SharedSrtp>, Option<SharedSrtp>) =
            match (tx_srtp_ctx, rx_srtp_ctx) {
                (Some(tx), Some(rx)) => {
                    log::info!("MediaSession: SRTP enabled with separate TX and RX contexts");
                    (
                        Some(Arc::new(std::sync::Mutex::new(tx))),
                        Some(Arc::new(std::sync::Mutex::new(rx))),
                    )
                }
                (Some(tx), None) => {
                    log::info!("MediaSession: SRTP enabled with symmetric mode (shared context)");
                    let shared = Arc::new(std::sync::Mutex::new(tx));
                    (Some(shared.clone()), Some(shared))
                }
                _ => {
                    log::info!("MediaSession: No SRTP - using plain RTP");
                    (None, None)
                }
            };
        #[cfg(not(feature = "srtp"))]
        let (tx_srtp, rx_srtp): (Option<SharedSrtp>, Option<SharedSrtp>) = (None, None);

        // RTCP socket (RTP port + 1), bound with the RTP one
        let rtcp_socket = Arc::new(rtcp_socket);
        let remote_rtcp_addr: SocketAddr =
            format!("{}:{}", remote_addr.ip(), remote_addr.port() + 1)
                .parse()
                .unwrap_or(remote_addr);

        // The outbound sequence and timestamp counters, shared by the audio
        // TX thread, the keepalive sender and DTMF so they form one stream.
        let tx_seq = Arc::new(AtomicU16::new(rand::random()));
        let tx_ts = Arc::new(AtomicU32::new(rand::random()));
        let tx_payload_type = Arc::new(std::sync::atomic::AtomicU8::new(codec_type.payload_type()));

        // Start TX thread (microphone → RTP)
        #[cfg(feature = "device")]
        {
            let tx_socket = rtp_socket.clone();
            let tx_seq_ref = tx_seq.clone();
            let tx_ts_ref = tx_ts.clone();
            let tx_pt_ref = tx_payload_type.clone();
            let tx_muted = muted.clone();
            let tx_running = running.clone();
            let tx_counters = counters.clone();
            let tx_learned = learned_remote.clone();
            let tx_srtp_ctx = tx_srtp.clone();
            let tx_recorder = tx_recorder_handle.clone();

            let tx_input_device = input_device_name.clone();
            let tx_level_ref = tx_level.clone();
            let tx_voice = voice.clone();
            let tx_dtx = dtx.clone();
            let tx_tone = outgoing_tone;
            let tx_tap = tap_mic.clone();
            let tx_filter = capture_filter.clone();
            let tx_tap_close = tap_mic.clone();
            std::thread::spawn(move || {
                crate::audio_tap::run_closing_tap(&tx_tap_close, || {
                    if let Err(e) = run_audio_tx(
                        tx_socket,
                        remote_addr,
                        ssrc,
                        codec_type,
                        tx_seq_ref,
                        tx_ts_ref,
                        tx_pt_ref,
                        tx_muted,
                        tx_running,
                        encoder,
                        tx_counters,
                        tx_learned,
                        tx_srtp_ctx,
                        tx_recorder,
                        tx_input_device,
                        tx_level_ref,
                        tx_voice,
                        tx_dtx,
                        tx_tone,
                        tx_tap,
                        tx_filter,
                    ) {
                        log::error!("Audio TX error: {}", e);
                    }
                });
            });
        }

        // Start RX thread (RTP → speaker)
        #[cfg(feature = "device")]
        {
            let rx_socket = rtp_socket.clone();
            let rx_running = running.clone();
            let rx_counters = counters.clone();
            let rx_learned = learned_remote.clone();
            let rx_srtp_ctx = rx_srtp.clone();
            let rx_recorder = rx_recorder_handle.clone();

            let rx_output_device = output_device_name;
            let rx_level_ref = rx_level.clone();
            let rx_voice = voice.clone();
            let rx_pt_ref = tx_payload_type.clone();
            let rx_tone = local_tone;
            let rx_tap = tap_remote.clone();
            let rx_filter = render_filter.clone();
            let rx_tap_close = tap_remote.clone();
            std::thread::spawn(move || {
                crate::audio_tap::run_closing_tap(&rx_tap_close, || {
                    if let Err(e) = run_audio_rx(
                        rx_socket,
                        codec_type,
                        rx_pt_ref,
                        rx_running,
                        decoder,
                        rx_counters,
                        rx_learned,
                        rx_srtp_ctx,
                        rx_recorder,
                        rx_output_device,
                        rx_level_ref,
                        rx_voice,
                        rx_tone,
                        rx_tap,
                        rx_filter,
                    ) {
                        log::error!("Audio RX error: {}", e);
                    }
                });
            });
        }

        // Start RTCP task (uses TX context for protect, RX context for unprotect)
        {
            let rtcp_running = running.clone();
            let rtcp_counters = counters.clone();
            let rtcp_tx_srtp = tx_srtp.clone();
            let rtcp_rx_srtp = rx_srtp;
            let rtcp_tx_ts = tx_ts.clone();
            tokio::spawn(async move {
                run_rtcp(
                    rtcp_socket,
                    remote_rtcp_addr,
                    ssrc,
                    codec_type.clock_rate(),
                    rtcp_tx_ts,
                    rtcp_running,
                    rtcp_counters,
                    rtcp_tx_srtp,
                    rtcp_rx_srtp,
                )
                .await;
            });
        }

        log::info!(
            "Media session started: local RTP :{}, remote {}, codec {:?}",
            local_rtp_port,
            remote_addr,
            codec_type,
        );

        Ok(Self {
            dtx,
            tone,
            #[cfg(feature = "device")]
            tap_remote,
            #[cfg(feature = "device")]
            tap_mic,
            #[cfg(feature = "device")]
            capture_filter,
            #[cfg(feature = "device")]
            render_filter,
            muted,
            running,
            counters,
            codec: codec_type,
            learned_remote,
            rtp_socket,
            ssrc,
            remote_addr,
            recorder: Arc::new(std::sync::Mutex::new(None)),
            tx_recorder_handle,
            rx_recorder_handle,
            conference_mode: Arc::new(AtomicBool::new(false)),
            tx_level,
            rx_level,
            voice,
            tx_seq,
            tx_ts,
            #[cfg(feature = "srtp")]
            tx_srtp,
            dtmf_payload_type: std::sync::atomic::AtomicU8::new(101),
            dtmf_clock_rate: AtomicU32::new(8000),
            tx_payload_type,
        })
    }

    /// Whether echo cancellation and noise suppression are running on this call.
    ///
    /// False when the crate was built without the `audio-proc` feature, when
    /// the host never enabled it, or when the two audio devices could not agree
    /// on a sample rate the canceller supports — the log says which. Worth
    /// showing in a UI, so a user who turned echo cancellation on can tell
    /// whether it actually started.
    #[must_use]
    pub fn voice_processing_active(&self) -> bool {
        self.voice.is_active()
    }

    /// What voice processing this session was started with.
    #[must_use]
    pub fn voice_processing_config(&self) -> crate::audio_proc::VoiceProcessorConfig {
        self.voice.config()
    }

    /// Set the telephone-event payload type for DTMF, from the peer's SDP.
    ///
    /// Defaults to 101. A peer that offers `a=rtpmap:<pt> telephone-event/8000`
    /// with a different number would otherwise drop every digit, since they
    /// arrived on a payload type it did not negotiate.
    pub fn set_dtmf_payload_type(&self, pt: u8) {
        self.dtmf_payload_type.store(pt, Ordering::Relaxed);
    }

    /// Set the clock rate of the negotiated telephone-event payload.
    ///
    /// Defaults to 8000, the rate of `telephone-event/8000`. RFC 4733 §2.1
    /// measures an event's duration and timestamp in the event payload's own
    /// clock, so when the peer negotiated `telephone-event/48000` to go with
    /// Opus, each 20 ms packet must report 960 units, not 160 — otherwise the
    /// far end hears a 3 ms blip and ignores the digit. A rate of 0 is
    /// ignored.
    pub fn set_dtmf_clock_rate(&self, clock_rate: u32) {
        if clock_rate == 0 {
            log::warn!("Ignoring a telephone-event clock rate of 0");
            return;
        }
        self.dtmf_clock_rate.store(clock_rate, Ordering::Relaxed);
    }

    /// Set the payload type outgoing audio is sent on, from the peer's SDP.
    ///
    /// Defaults to the codec's conventional number (0, 8, 18, 111). A peer
    /// that carries Opus on another dynamic payload type — say 96 — would
    /// otherwise receive every packet marked 111 and drop it. See
    /// [`crate::codec::negotiate_codec_with_pt`].
    pub fn set_audio_payload_type(&self, pt: u8) {
        self.tx_payload_type.store(pt, Ordering::Relaxed);
    }

    /// Turn discontinuous transmission on or off, for codecs that have it
    /// (G.729 Annex B). With it on, silence goes out as an occasional
    /// 2-byte comfort-noise update instead of a packet every 20 ms, muted
    /// keepalives included. Only for a peer that negotiated it
    /// (`annexb=yes` for G.729). Takes effect from the next packet; returns
    /// whether the session's codec supports DTX.
    pub fn set_dtx(&self, enabled: bool) -> bool {
        self.dtx.store(enabled, Ordering::Relaxed);
        self.codec == CodecType::G729
    }

    /// Play a short tone into the call, for example a recording consent beep.
    ///
    /// The tone is mixed into the outgoing audio after microphone processing
    /// and before encoding, and into the local playback, so both parties hear
    /// it. It is sent while the microphone is muted too. The two paths play
    /// it from separate positions, so each hears all of it; the local one is
    /// paced by the playout timer, not by incoming packets. A call recording
    /// contains the tone on both channels. It replaces a tone already
    /// playing. A tone without a repeat interval ends on its own; one
    /// with a repeat interval plays until [`Self::stop_tone`]. It is rendered at
    /// the codec's PCM rate, and has no effect in a session with no audio
    /// threads (the `device` feature).
    pub fn play_tone(&self, tone: ToneSpec) -> Result<()> {
        self.tone.play(tone, self.codec.pcm_rate())
    }

    /// Stop the tone playing, if one is.
    pub fn stop_tone(&self) {
        self.tone.stop();
    }

    /// Send an RFC 4733 DTMF digit as telephone-event packets.
    ///
    /// The packets continue the audio stream's own sequence and SSRC and share
    /// the current audio timestamp as the event's start time, and are
    /// encrypted with the same SRTP context — so a digit is not dropped for
    /// jumping the sequence number or for arriving in the clear on an
    /// encrypted call.
    pub fn send_dtmf(&self, digit: &str) {
        let event_code: u8 = match digit {
            "0" => 0,
            "1" => 1,
            "2" => 2,
            "3" => 3,
            "4" => 4,
            "5" => 5,
            "6" => 6,
            "7" => 7,
            "8" => 8,
            "9" => 9,
            "*" => 10,
            "#" => 11,
            _ => {
                log::warn!("Unknown DTMF digit: {}", digit);
                return;
            }
        };

        let socket = self.rtp_socket.clone();
        let ssrc = self.ssrc;
        let dest = self
            .learned_remote
            .lock()
            .ok()
            .and_then(|g| *g)
            .unwrap_or(self.remote_addr);
        let counters = self.counters.clone();
        let seq = self.tx_seq.clone();
        // One timestamp for the whole event: it marks when the tone began
        // (RFC 4733 §2.1). Snapshot the audio stream's current timestamp and
        // put it on the event payload's clock, which is where the event's
        // timestamp and duration are measured.
        let event_rate = self.dtmf_clock_rate.load(Ordering::Relaxed);
        let event_ts = dtmf_event_timestamp(
            self.tx_ts.load(Ordering::Relaxed),
            self.codec.clock_rate(),
            event_rate,
        );
        let durations = dtmf_durations(event_rate);
        let pt = self.dtmf_payload_type.load(Ordering::Relaxed);
        #[cfg(feature = "srtp")]
        let srtp = self.tx_srtp.clone();

        tokio::spawn(async move {
            let volume: u8 = 10;

            // Build one telephone-event RTP packet.
            let build = |marker: bool, is_end: bool, duration: u16| -> Vec<u8> {
                let current_seq = seq.fetch_add(1, Ordering::Relaxed);
                telephone_event_packet(
                    pt,
                    current_seq,
                    event_ts,
                    ssrc,
                    event_code,
                    volume,
                    marker,
                    is_end,
                    duration,
                )
            };

            // Protect with SRTP when the call is encrypted; send plain otherwise.
            let send = |packet: Vec<u8>| {
                #[cfg(feature = "srtp")]
                let packet = protect_for_send(srtp.as_ref(), packet, seal_rtp);
                let socket = socket.clone();
                let counters = counters.clone();
                async move {
                    #[cfg(feature = "srtp")]
                    let Some(packet) = packet else {
                        return;
                    };
                    if socket.send_to(&packet, dest).await.is_ok() {
                        counters.record_sent(packet.len() as u64);
                    }
                }
            };

            for (i, &duration) in durations.iter().enumerate() {
                let is_end = i == durations.len() - 1;
                send(build(i == 0, is_end, duration)).await;

                // The end packet is sent three times total for resilience
                // against loss, as recommended for the final event report.
                if is_end {
                    for _ in 0..2 {
                        send(build(false, true, duration)).await;
                    }
                }

                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        });
    }

    /// Replace the optional microphone filter on a control thread. Runs
    /// after device echo control and before taps, local tones and encoding.
    /// Pass `None` to detach it. Muted audio never enters the filter.
    #[cfg(feature = "device")]
    pub fn set_capture_filter(&self, filter: Option<Box<dyn crate::audio_proc::PcmFilter>>) {
        self.capture_filter.replace(filter);
    }

    /// Replace the optional speaker filter on a control thread. Runs after
    /// decoding and loss concealment, before taps, local tones and playback.
    /// The echo canceller observes the final speaker signal. Pass `None` to
    /// detach the filter.
    #[cfg(feature = "device")]
    pub fn set_render_filter(&self, filter: Option<Box<dyn crate::audio_proc::PcmFilter>>) {
        self.render_filter.replace(filter);
    }

    /// Set mute state.
    pub fn set_mute(&self, mute: bool) {
        self.muted.store(mute, Ordering::Relaxed);
        #[cfg(feature = "device")]
        if mute {
            self.capture_filter.request_reset();
        }
    }

    /// Check if muted.
    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Relaxed)
    }

    /// Enable or disable conference mode for this session.
    /// In conference mode, audio from this session participates in multi-party mixing.
    pub fn set_conference_mode(&self, enabled: bool) {
        self.conference_mode.store(enabled, Ordering::Relaxed);
    }

    /// Check if conference mode is enabled.
    pub fn is_conference_mode(&self) -> bool {
        self.conference_mode.load(Ordering::Relaxed)
    }

    /// Get current statistics.
    pub fn stats(&self) -> RtpStats {
        self.counters.snapshot()
    }

    /// Get the current microphone audio level (RMS, 0.0-1.0).
    pub fn tx_audio_level(&self) -> f32 {
        f32::from_bits(self.tx_level.load(Ordering::Relaxed))
    }

    /// Get the current speaker/received audio level (RMS, 0.0-1.0).
    pub fn rx_audio_level(&self) -> f32 {
        f32::from_bits(self.rx_level.load(Ordering::Relaxed))
    }

    /// Get the codec in use.
    pub fn codec(&self) -> CodecType {
        self.codec
    }

    /// Get the SSRC.
    pub fn ssrc(&self) -> u32 {
        self.ssrc
    }

    /// Get the remote address.
    pub fn remote_addr(&self) -> SocketAddr {
        self.remote_addr
    }

    /// Get the learned remote address (for symmetric RTP/comedia).
    pub fn learned_remote(&self) -> Option<SocketAddr> {
        self.learned_remote.lock().ok().and_then(|g| *g)
    }

    /// Start recording the call to a WAV file.
    ///
    /// The recording captures both TX (microphone) and RX (speaker) audio
    /// as a stereo WAV file with TX on the left channel and RX on the right.
    ///
    /// # Arguments
    /// * `output_path` - Path for the output WAV file
    pub fn start_recording(&self, output_path: std::path::PathBuf) -> Result<()> {
        // The audio threads hand the recorder PCM at the codec's own rate, so
        // the WAV header says that rate: 8 kHz for G.711/G.729, 48 kHz for
        // Opus. The hardcoded 8000 made an Opus recording play six times slow.
        let recorder = CallRecorder::new(output_path, self.codec.pcm_rate());

        // Get handles for TX and RX
        let tx_handle = recorder.tx_handle();
        let rx_handle = recorder.rx_handle();

        // Start recording
        recorder.start();

        // Store handles for the audio threads to use
        if let Ok(mut handle) = self.tx_recorder_handle.lock() {
            *handle = Some(tx_handle);
        }
        if let Ok(mut handle) = self.rx_recorder_handle.lock() {
            *handle = Some(rx_handle);
        }

        // Store the recorder
        if let Ok(mut rec) = self.recorder.lock() {
            *rec = Some(recorder);
        }

        log::info!("Call recording started");
        Ok(())
    }

    /// Stop recording and save the WAV file.
    ///
    /// Returns the path to the saved recording.
    pub fn stop_recording(&self) -> Result<Option<std::path::PathBuf>> {
        // Clear handles first
        if let Ok(mut handle) = self.tx_recorder_handle.lock() {
            *handle = None;
        }
        if let Ok(mut handle) = self.rx_recorder_handle.lock() {
            *handle = None;
        }

        // Stop and save
        if let Ok(mut rec) = self.recorder.lock()
            && let Some(recorder) = rec.take()
        {
            let path = recorder
                .stop()
                .map_err(|e| Error::device(format!("Recording save failed: {}", e)))?;
            log::info!("Call recording stopped and saved");
            return Ok(Some(path));
        }

        Ok(None)
    }

    /// Check if recording is currently active.
    pub fn is_recording(&self) -> bool {
        self.recorder
            .lock()
            .ok()
            .and_then(|r| r.as_ref().map(super::recorder::CallRecorder::is_recording))
            .unwrap_or(false)
    }

    /// Get a clone of the TX recorder handle (for audio thread integration).
    pub fn get_tx_recorder_handle(&self) -> Option<RecorderHandle> {
        self.tx_recorder_handle.lock().ok().and_then(|h| h.clone())
    }

    /// Get a clone of the RX recorder handle (for audio thread integration).
    pub fn get_rx_recorder_handle(&self) -> Option<RecorderHandle> {
        self.rx_recorder_handle.lock().ok().and_then(|h| h.clone())
    }

    /// Listen to one side of the call as PCM, for live captions or similar.
    ///
    /// Frames are described by [`AudioTapFrame`](crate::AudioTapFrame).
    /// `capacity` is how many 20 ms frames may queue before new ones are
    /// dropped (and counted) instead; a few seconds' worth (100 or so) rides
    /// out a consumer that stalls briefly. A source has one subscriber:
    /// subscribing again replaces the earlier one, whose stream then ends.
    #[cfg(feature = "device")]
    pub fn subscribe_audio_tap(&self, source: AudioTapSource, capacity: usize) -> AudioTapReceiver {
        // A stopped session, or one whose audio thread has ended, closed its
        // taps: the receiver comes back already ended, not waiting forever.
        self.tap(source).subscribe(capacity)
    }

    /// Stop delivering one source. The receiver drains what is queued and
    /// then reports the end of the stream. A no-op without a subscriber.
    #[cfg(feature = "device")]
    pub fn unsubscribe_audio_tap(&self, source: AudioTapSource) {
        self.tap(source).unsubscribe();
    }

    #[cfg(feature = "device")]
    fn tap(&self, source: AudioTapSource) -> &Arc<AudioTap> {
        match source {
            AudioTapSource::Remote => &self.tap_remote,
            AudioTapSource::Microphone => &self.tap_mic,
        }
    }

    /// Stop the media session.
    pub fn stop(&self) {
        self.running.store(false, Ordering::Relaxed);
        // End any listener's stream: nothing more will be published, and a
        // caption task parked in `recv` would otherwise wait forever.
        #[cfg(feature = "device")]
        {
            self.capture_filter.close();
            self.render_filter.close();
            self.tap_remote.close();
            self.tap_mic.close();
        }
        log::info!("Media session stopped");
    }
}

impl Drop for MediaSession {
    fn drop(&mut self) {
        self.stop();
    }
}

impl std::fmt::Debug for MediaSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MediaSession")
            .field("codec", &self.codec)
            .field("ssrc", &self.ssrc)
            .field("remote_addr", &self.remote_addr)
            .field("muted", &self.muted.load(Ordering::Relaxed))
            .field("running", &self.running.load(Ordering::Relaxed))
            .finish()
    }
}

// --- Audio TX/RX implementation ---

/// The durations reported by the three packets of one DTMF digit, in
/// telephone-event clock units (RFC 4733 §2.5.1.2): 20, 40 and 60 ms of
/// tone, which at 8 kHz is 160/320/480 and at 48 kHz 960/1920/2880.
fn dtmf_durations(event_clock_rate: u32) -> [u16; 3] {
    let per_packet = u64::from(event_clock_rate) * u64::from(CodecType::PACKET_DURATION_MS) / 1000;
    let scaled = |n: u64| (per_packet * n).min(u64::from(u16::MAX)) as u16;
    [scaled(1), scaled(2), scaled(3)]
}

/// The audio stream's current timestamp expressed on the telephone-event
/// clock, which is the clock an event's timestamp is measured in (RFC 4733
/// §2.1). When the two clocks match — the usual case — this is the identity;
/// RFC 7160 §4.1 has the timestamp converted by the ratio of the rates when
/// they do not.
fn dtmf_event_timestamp(audio_ts: u32, audio_clock_rate: u32, event_clock_rate: u32) -> u32 {
    if audio_clock_rate == event_clock_rate || audio_clock_rate == 0 {
        return audio_ts;
    }
    (u64::from(audio_ts) * u64::from(event_clock_rate) / u64::from(audio_clock_rate)) as u32
}

/// One RFC 4733 telephone-event RTP packet: a 12-byte header followed by the
/// 4-byte event (event code, end flag + volume, 16-bit duration).
#[allow(clippy::too_many_arguments)]
fn telephone_event_packet(
    pt: u8,
    sequence: u16,
    timestamp: u32,
    ssrc: u32,
    event_code: u8,
    volume: u8,
    marker: bool,
    is_end: bool,
    duration: u16,
) -> Vec<u8> {
    let mut header = RtpHeader::new(pt, sequence, timestamp, ssrc);
    if marker {
        header = header.with_marker();
    }
    let end_flag: u8 = if is_end { 0x80 } else { 0x00 };
    let [hi, lo] = duration.to_be_bytes();
    header.packet_bytes(&[event_code, end_flag | (volume & 0x3F), hi, lo])
}

// Microphone capture: only exists with an audio device, like `run_audio_rx`.
#[cfg(feature = "device")]
fn run_audio_tx(
    socket: Arc<UdpSocket>,
    remote: SocketAddr,
    ssrc: u32,
    codec_type: CodecType,
    seq: Arc<AtomicU16>,
    ts: Arc<AtomicU32>,
    payload_type: Arc<std::sync::atomic::AtomicU8>,
    muted: Arc<AtomicBool>,
    running: Arc<AtomicBool>,
    encoder: Box<dyn AudioEncoder>,
    counters: RtpCounters,
    learned_remote: Arc<std::sync::Mutex<Option<SocketAddr>>>,
    _srtp: Option<SharedSrtp>,
    recorder_handle: Arc<std::sync::Mutex<Option<RecorderHandle>>>,
    input_device_name: Option<String>,
    tx_level: Arc<AtomicU32>,
    voice: Arc<VoiceProcessor>,
    dtx: Arc<AtomicBool>,
    tone: ToneConsumer,
    tap: Arc<AudioTap>,
    filter: Arc<crate::audio_proc::FilterSlot>,
) -> Result<()> {
    let host = crate::device::host();
    let device = match &input_device_name {
        Some(name) => {
            let mut found = None;
            if let Ok(devices) = host.input_devices() {
                for d in devices {
                    if let Ok(desc) = d.description()
                        && desc.name() == name.as_str()
                    {
                        found = Some(d);
                        break;
                    }
                }
            }
            found.or_else(|| {
                log::warn!("Input device '{}' not found, using default", name);
                crate::device::safe_default_input_device(&host)
            })
        }
        None => crate::device::safe_default_input_device(&host),
    }
    .ok_or_else(|| Error::device("No input device"))?;

    let default_config = device
        .default_input_config()
        .map_err(|e| Error::device(format!("No input config: {}", e)))?;

    let native_rate = default_config.sample_rate();
    log::info!("Audio TX: native rate = {} Hz", native_rate);

    let config = cpal::StreamConfig {
        channels: 1,
        sample_rate: default_config.sample_rate(),
        buffer_size: cpal::BufferSize::Default,
    };

    // The encoder runs at the codec's own PCM rate: 8 kHz for G.711 and
    // G.729, 48 kHz for Opus. Everything between the microphone and the
    // encoder is resampled from the device rate to this one.
    let codec_rate = codec_type.pcm_rate();
    let resample_ratio = codec_rate as f64 / native_rate as f64;
    log::info!(
        "Audio TX: {} at {} Hz PCM, {} samples per packet, RTP clock {} Hz",
        codec_type,
        codec_rate,
        codec_type.pcm_samples_per_packet(),
        codec_type.clock_rate()
    );

    // Create a multi-threaded runtime for async UDP sends from audio callback
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .map_err(|e| Error::device(format!("Failed to create TX runtime: {}", e)))?;
    let rt_handle = rt.handle().clone();

    // The RTP timestamp advances by one packet's worth of the codec's media
    // clock: 160 for the 8 kHz codecs, 960 for Opus. This is per *packet*,
    // not per codec frame — G.729's frame is 10 ms, and striding by that
    // while sending 20 ms packets ran its timestamp at half speed.
    let rtp_ts_stride = codec_type.rtp_ticks_per_packet();
    let encoder = Arc::new(std::sync::Mutex::new(TxEncoder {
        encoder,
        scratch: Vec::new(),
        audio_end: None,
    }));
    let sample_buffer = Arc::new(std::sync::Mutex::new(Vec::<f32>::with_capacity(1024)));
    let samples_per_frame = codec_type.pcm_samples_per_packet();
    let native_samples_per_frame = ((samples_per_frame as f64) / resample_ratio).ceil() as usize;

    // Persistent TX resampler: native rate → codec rate (e.g. 48kHz → 8kHz)
    let tx_resampler = Arc::new(std::sync::Mutex::new(StreamResampler::new(
        native_rate,
        codec_rate,
        native_samples_per_frame,
    )));

    // Resampled PCM waiting to be encoded. The resampler's output length can
    // differ from the packet size by a sample either way, and both libopus
    // and G.729 want exactly one packet's worth per call: libopus refuses
    // any other length and G.729 drops the remainder. This buffer absorbs
    // the drift so every encode sees exactly `samples_per_frame` samples.
    let pending_pcm: Arc<std::sync::Mutex<Vec<i16>>> = Arc::new(std::sync::Mutex::new(
        Vec::with_capacity(samples_per_frame * 2),
    ));

    // Silence PCM buffer for muted/keepalive packets (one packet of silence)
    let mut silence_pcm: Vec<i16> = vec![0i16; samples_per_frame];

    let cb_running = running.clone();
    let cb_muted = muted.clone();
    let cb_seq = seq.clone();
    let cb_ts = ts.clone();
    let cb_encoder = encoder.clone();
    let cb_dtx = dtx.clone();
    let mut cb_tone = tone.clone();
    let cb_socket = socket.clone();
    let cb_learned = learned_remote.clone();
    let cb_counters = counters.clone();
    let cb_rt = rt_handle.clone();
    let cb_recorder = recorder_handle.clone();
    let cb_resampler = tx_resampler.clone();
    let cb_pending = pending_pcm.clone();
    let cb_pt = payload_type.clone();
    let cb_tap = tap;
    #[cfg(feature = "srtp")]
    let cb_srtp = _srtp.clone();

    // Counter for logging mic audio packets (only log periodically to avoid spam)
    let mic_packet_count = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let cb_mic_count = mic_packet_count.clone();
    let first_audio_logged = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let cb_first_logged = first_audio_logged.clone();

    // Echo cancellation and noise suppression, if the host enabled them. Owned
    // by this callback: it holds the framing remainder, so it cannot be shared.
    let mut capture_path = voice.capture_path(native_rate);
    // Mute stops feeding the canceller. Tracked so the stale partial frame from
    // before the mute is not spliced onto the first frame after it.
    let mut was_muted = false;
    // Samples the device skipped, from its capture timestamps.
    let mut continuity = crate::tx_health::CaptureContinuity::default();
    let cb_gap_counters = counters.clone();

    let stream = device
        .build_input_stream(
            config,
            move |data: &[f32], info: &cpal::InputCallbackInfo| {
                if !cb_running.load(Ordering::Relaxed) {
                    return;
                }

                // One channel, so one sample per frame.
                let len =
                    std::time::Duration::from_secs_f64(data.len() as f64 / f64::from(native_rate));
                let capture = info
                    .timestamp()
                    .capture
                    .duration_since(cpal::StreamInstant::ZERO);
                let skipped = continuity.on_callback(capture, len);

                // When muted, skip mic data processing but let keepalive task send silence
                if cb_muted.load(Ordering::Relaxed) {
                    was_muted = true;
                    // The keepalive loop is the one sending: follow the tone's
                    // list so this path pins no old steps.
                    cb_tone.keep_up();
                    return;
                }
                if was_muted {
                    was_muted = false;
                    capture_path.reset();
                    filter.request_reset();
                    if let Ok(mut input) = sample_buffer.lock() {
                        input.clear();
                    }
                    if let Ok(mut partial) = cb_pending.lock() {
                        partial.clear();
                    }
                } else if skipped > 0 {
                    // Gaps while muted are never heard; nor is the first
                    // callback after a mute, which may be a fresh stream.
                    filter.request_reset();
                    cb_gap_counters.record_mic_gaps(skipped);
                }

                // Cancel echo and suppress noise before anything else sees the
                // audio, so the level meter, the recording and the far end all
                // get the same cleaned signal. Returns fewer samples than it was
                // given until the first 10 ms frame completes.
                let data = capture_path.process(data);

                let mut buffer = match sample_buffer.lock() {
                    Ok(b) => b,
                    Err(_) => return,
                };
                buffer.extend_from_slice(data);

                while buffer.len() >= native_samples_per_frame {
                    let chunk: Vec<f32> = buffer.drain(..native_samples_per_frame).collect();

                    // Calculate audio level (RMS) and store for level meter
                    let rms: f32 =
                        (chunk.iter().map(|s| s * s).sum::<f32>() / chunk.len() as f32).sqrt();
                    tx_level.store(rms.to_bits(), Ordering::Relaxed);

                    // Use persistent streaming resampler for glitch-free audio
                    let resampled = match cb_resampler.lock() {
                        Ok(mut r) => r.process(&chunk),
                        Err(_) => resample_linear(&chunk, native_rate, codec_rate),
                    };
                    let mut pending = match cb_pending.lock() {
                        Ok(p) => p,
                        Err(_) => continue,
                    };
                    pending.extend(f32_to_i16(&resampled));

                    // Send exactly one packet's worth of samples per encode.
                    while pending.len() >= samples_per_frame {
                        let mut pcm: Vec<i16> = pending.drain(..samples_per_frame).collect();

                        filter.process(&mut pcm, codec_rate, samples_per_frame);

                        // Live-caption tap: the processed microphone audio,
                        // before any injected tone, so captions transcribe the
                        // speaker and not the consent beep. One atomic load when
                        // unused.
                        cb_tap.publish(codec_rate, &pcm);

                        // The injected tone goes in after capture processing and
                        // before the encoder, so the far end and the recording get
                        // the same frame, and the codec sees the tone as signal.
                        cb_tone.mix_into(&mut pcm);

                        // Record TX audio if recording is active
                        if let Ok(handle) = cb_recorder.lock()
                            && let Some(ref rec) = *handle
                        {
                            rec.add_samples(&pcm);
                        }

                        let pt = cb_pt.load(Ordering::Relaxed);
                        let packets = match cb_encoder.lock() {
                            Ok(mut tx) => {
                                tx.encoder.set_dtx(cb_dtx.load(Ordering::Relaxed));
                                tx.packets(&pcm, &cb_seq, &cb_ts, rtp_ts_stride, pt, ssrc)
                            }
                            Err(_) => continue,
                        };
                        for (current_seq, packet) in packets {
                            #[cfg(feature = "srtp")]
                            let Some(send_packet) =
                                protect_for_send(cb_srtp.as_ref(), packet, seal_rtp)
                            else {
                                continue;
                            };

                            #[cfg(not(feature = "srtp"))]
                            let send_packet = packet;

                            cb_counters.record_sent(send_packet.len() as u64);

                            // Log first audio packet and then periodically (every 50 packets = ~1 second)
                            let count = cb_mic_count.fetch_add(1, Ordering::Relaxed);
                            if !cb_first_logged.swap(true, Ordering::Relaxed) {
                                log::info!("Audio TX: first mic packet captured, rms={:.4}", rms);
                            } else if count.is_multiple_of(50) {
                                log::debug!(
                                    "Audio TX: sent {} mic packets, seq={}, rms={:.4}",
                                    count + 1,
                                    current_seq,
                                    rms
                                );
                            }

                            let dest = cb_learned.lock().ok().and_then(|g| *g).unwrap_or(remote);
                            let socket = cb_socket.clone();
                            cb_rt.spawn(async move {
                                let _ = socket.send_to(&send_packet, dest).await;
                            });
                        }
                    }
                }
            },
            |err| log::error!("Audio input error: {}", err),
            None,
        )
        .map_err(|e| Error::device(format!("Failed to build input stream: {}", e)))?;

    stream
        .play()
        .map_err(|e| Error::device(format!("Failed to start input: {}", e)))?;
    let device_name = device
        .description()
        .ok()
        .map_or_else(|| "unknown".to_string(), |d| d.name().to_string());
    log::info!(
        "Audio TX: microphone stream started on device '{}'",
        device_name
    );

    // Keepalive/silence packet sender - sends RTP every 20ms when muted or as initial NAT punch
    // This ensures NAT pinholes stay open and symmetric RTP works even without mic input
    let keepalive_running = running.clone();
    let keepalive_muted = muted.clone();
    let keepalive_socket = socket.clone();
    let keepalive_learned = learned_remote.clone();
    let keepalive_counters = counters.clone();
    let keepalive_encoder = encoder.clone();
    let keepalive_dtx = dtx;
    let mut keepalive_tone = tone;
    let keepalive_recorder = recorder_handle.clone();
    #[cfg(feature = "srtp")]
    let keepalive_srtp = _srtp.clone();

    std::thread::spawn(move || {
        let rt = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(e) => {
                log::error!("Failed to create keepalive runtime: {}", e);
                return;
            }
        };

        rt.block_on(async {
            // Every send of this loop sits on a fixed 20 ms grid, so the
            // muted stream runs at real time whatever the encode and send
            // take, and every wake-up is checked for lateness: this thread
            // wakes each slot muted or not, so it is the machine's probe for
            // whether it can run the media threads on time.
            let mut pacer = crate::tx_health::FramePacer::new(crate::tx_health::FRAME);
            let on_slot = |late: std::time::Duration| {
                if late >= crate::tx_health::LATE_SEND {
                    keepalive_counters.record_late_send();
                }
            };

            // Send initial NAT punch packets immediately (5 packets over 100ms)
            for _ in 0..5 {
                // Not counted: these slots run while the call's devices are
                // still opening, which says nothing about the machine.
                pacer.wait().await;
                if !keepalive_running.load(Ordering::Relaxed) {
                    return;
                }

                punch_frame(&mut silence_pcm);
                let pt = payload_type.load(Ordering::Relaxed);
                let packets = match keepalive_encoder.lock() {
                    Ok(mut tx) => {
                        tx.encoder.set_dtx(keepalive_dtx.load(Ordering::Relaxed));
                        tx.packets(&silence_pcm, &seq, &ts, rtp_ts_stride, pt, ssrc)
                    }
                    Err(_) => Vec::new(),
                };
                for (_, packet) in packets {
                    #[cfg(feature = "srtp")]
                    let Some(send_packet) =
                        protect_for_send(keepalive_srtp.as_ref(), packet, seal_rtp)
                    else {
                        continue;
                    };

                    #[cfg(not(feature = "srtp"))]
                    let send_packet = packet;

                    keepalive_counters.record_sent(send_packet.len() as u64);

                    let dest = keepalive_learned
                        .lock()
                        .ok()
                        .and_then(|g| *g)
                        .unwrap_or(remote);
                    let _ = keepalive_socket.send_to(&send_packet, dest).await;
                }
            }

            log::info!("Sent initial NAT punch packets to {}", remote);

            // Continue sending keepalive silence packets when muted (every 20ms)
            while keepalive_running.load(Ordering::Relaxed) {
                on_slot(pacer.wait().await);

                if !keepalive_running.load(Ordering::Relaxed) {
                    break;
                }

                // Only send keepalive when muted (normal audio TX handles unmuted case)
                if !keepalive_muted.load(Ordering::Relaxed) {
                    // The microphone callback is the one sending: follow the
                    // tone's list so this path pins no old steps.
                    keepalive_tone.keep_up();
                    continue;
                }

                keepalive_frame(&mut silence_pcm, &mut keepalive_tone, &keepalive_recorder);
                let pt = payload_type.load(Ordering::Relaxed);
                let packets = match keepalive_encoder.lock() {
                    Ok(mut tx) => {
                        tx.encoder.set_dtx(keepalive_dtx.load(Ordering::Relaxed));
                        tx.packets(&silence_pcm, &seq, &ts, rtp_ts_stride, pt, ssrc)
                    }
                    Err(_) => Vec::new(),
                };
                for (_, packet) in packets {
                    #[cfg(feature = "srtp")]
                    let Some(send_packet) =
                        protect_for_send(keepalive_srtp.as_ref(), packet, seal_rtp)
                    else {
                        continue;
                    };

                    #[cfg(not(feature = "srtp"))]
                    let send_packet = packet;

                    keepalive_counters.record_sent(send_packet.len() as u64);

                    let dest = keepalive_learned
                        .lock()
                        .ok()
                        .and_then(|g| *g)
                        .unwrap_or(remote);
                    let _ = keepalive_socket.send_to(&send_packet, dest).await;
                }
            }
        });
    });

    while running.load(Ordering::Relaxed) {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    drop(stream);
    drop(rt); // Shutdown the TX runtime after stream is done
    Ok(())
}

/// One NAT punch frame: silence. The punch frames go out while the microphone
/// callback may already be running, so they do not take the tone: a tone
/// played in that window stays whole for the path that sends audio.
#[cfg(feature = "device")]
fn punch_frame(pcm: &mut [i16]) {
    pcm.fill(0);
}

/// One muted keepalive frame: silence with the tone in it while one is
/// playing, which is what carries the tone to the far end while the
/// microphone is muted. A frame that carries the tone is also recorded on the
/// TX channel, since the microphone callback records nothing while muted and
/// the recording would otherwise lack the tone the far end heard.
#[cfg(feature = "device")]
fn keepalive_frame(
    pcm: &mut [i16],
    tone: &mut ToneConsumer,
    recorder: &std::sync::Mutex<Option<RecorderHandle>>,
) {
    pcm.fill(0);
    if tone.mix_into(pcm)
        && let Ok(handle) = recorder.lock()
        && let Some(rec) = handle.as_ref()
    {
        rec.add_samples(pcm);
    }
}

/// The session's encoder, shared by the microphone callback and the
/// keepalive sender, with where its last audio packet ended.
#[cfg(feature = "device")]
struct TxEncoder {
    scratch: Vec<crate::codec::EncodedPacket>,
    encoder: Box<dyn AudioEncoder>,
    /// The RTP timestamp just past the last audio packet sent. A packet that
    /// does not start here follows a gap and starts a talkspurt.
    audio_end: Option<u32>,
}

#[cfg(feature = "device")]
impl TxEncoder {
    /// Encode one packet's worth of `pcm` into plaintext RTP, numbered and
    /// clocked from the shared counters: usually one packet; with DTX none
    /// in silence, or two at a talkspurt boundary. The RTP clock advances
    /// one packet's worth either way. Returns each packet's sequence number
    /// and bytes.
    fn packets(
        &mut self,
        pcm: &[i16],
        seq: &AtomicU16,
        ts: &AtomicU32,
        stride: u32,
        pt: u8,
        ssrc: u32,
    ) -> Vec<(u16, Vec<u8>)> {
        let base = ts.fetch_add(stride, Ordering::Relaxed);
        let encoded = self.encoder.encode_packets_into(pcm, &mut self.scratch);
        let mut out = Vec::with_capacity(encoded.len());
        for p in encoded {
            let t = base.wrapping_add(p.offset);
            let s = seq.fetch_add(1, Ordering::Relaxed);
            let mut header = RtpHeader::new(pt, s, t, ssrc);
            if self.audio_end.is_some_and(|end| end != t) {
                header = header.with_marker();
            }
            self.audio_end = Some(t.wrapping_add(p.duration));
            #[cfg(feature = "srtp")]
            let tailroom = crate::srtp::AUTH_TAG_LEN;
            #[cfg(not(feature = "srtp"))]
            let tailroom = 0;
            out.push((s, header.packet_with_tailroom(&p.payload, tailroom)));
        }
        out
    }
}

/// Fill one playback buffer from the jitter-smoothed sample queue.
///
/// Writes silence when there is nothing to play — while the pre-buffer fills,
/// after an underrun, or if the queue lock is poisoned. Split out of the output
/// callback so that every one of those paths still produces a full buffer of
/// samples for the echo canceller's reference stream; when this was inline, the
/// early returns skipped it.
#[cfg(feature = "device")]
fn fill_playback(
    data: &mut [f32],
    queue: &std::sync::Mutex<std::collections::VecDeque<f32>>,
    playback_started: &AtomicBool,
    pre_buffer_samples: usize,
) {
    let silence = |data: &mut [f32]| data.fill(0.0);

    let Ok(mut buffer) = queue.lock() else {
        silence(data);
        return;
    };

    // Don't start draining until we have enough pre-buffered audio.
    if !playback_started.load(Ordering::Relaxed) {
        if buffer.len() < pre_buffer_samples {
            silence(data);
            return;
        }
        playback_started.store(true, Ordering::Relaxed);
        log::info!(
            "Audio RX: pre-buffer filled ({} samples), starting playback",
            buffer.len()
        );
    }

    // If the buffer runs dry, pause playback to re-buffer rather than emit a
    // click on every callback.
    if buffer.is_empty() {
        playback_started.store(false, Ordering::Relaxed);
        log::debug!("Audio RX: buffer underrun, re-buffering");
        silence(data);
        return;
    }

    for out in data.iter_mut() {
        *out = buffer.pop_front().unwrap_or(0.0);
    }
}

#[cfg(feature = "device")]
fn run_audio_rx(
    socket: Arc<UdpSocket>,
    codec_type: CodecType,
    payload_type: Arc<std::sync::atomic::AtomicU8>,
    running: Arc<AtomicBool>,
    mut decoder: Box<dyn AudioDecoder>,
    counters: RtpCounters,
    learned_remote: Arc<std::sync::Mutex<Option<SocketAddr>>>,
    _srtp: Option<SharedSrtp>,
    recorder_handle: Arc<std::sync::Mutex<Option<RecorderHandle>>>,
    output_device_name: Option<String>,
    rx_level: Arc<AtomicU32>,
    voice: Arc<VoiceProcessor>,
    mut tone: ToneConsumer,
    tap: Arc<AudioTap>,
    filter: Arc<crate::audio_proc::FilterSlot>,
) -> Result<()> {
    use std::collections::VecDeque;

    let host = crate::device::host();
    let device = match &output_device_name {
        Some(name) => {
            let mut found = None;
            if let Ok(devices) = host.output_devices() {
                for d in devices {
                    if let Ok(desc) = d.description()
                        && desc.name() == name.as_str()
                    {
                        found = Some(d);
                        break;
                    }
                }
            }
            found.or_else(|| {
                log::warn!("Output device '{}' not found, using default", name);
                crate::device::safe_default_output_device(&host)
            })
        }
        None => crate::device::safe_default_output_device(&host),
    }
    .ok_or_else(|| Error::device("No output device"))?;

    let default_config = device
        .default_output_config()
        .map_err(|e| Error::device(format!("No output config: {}", e)))?;

    let native_rate = default_config.sample_rate();
    log::info!("Audio RX: native rate = {} Hz", native_rate);

    let config = cpal::StreamConfig {
        channels: 1,
        sample_rate: default_config.sample_rate(),
        buffer_size: cpal::BufferSize::Default,
    };

    // The decoder produces PCM at the codec's own rate (8 kHz for G.711 and
    // G.729, 48 kHz for Opus); it is resampled from there to the device.
    let codec_rate = codec_type.pcm_rate();
    let samples_per_packet = codec_type.pcm_samples_per_packet();
    // The RTP timestamp clock for jitter timing, which is a separate thing
    // from the PCM rate even though they agree for these codecs.
    let rtp_clock = codec_type.clock_rate();
    log::info!(
        "Audio RX: {} at {} Hz PCM, {} samples per packet, RTP clock {} Hz",
        codec_type,
        codec_rate,
        samples_per_packet,
        rtp_clock
    );

    // Pre-buffer: accumulate 60ms of audio before starting playback to absorb jitter
    let pre_buffer_samples = (native_rate as usize * 60) / 1000; // 60ms at native rate
    let max_buffer_samples = native_rate as usize / 2; // 500ms max buffer

    let sample_buffer: Arc<std::sync::Mutex<VecDeque<f32>>> = Arc::new(std::sync::Mutex::new(
        VecDeque::with_capacity(max_buffer_samples),
    ));
    let rx_buffer = sample_buffer.clone();
    let playback_started = Arc::new(AtomicBool::new(false));
    let pb_started = playback_started.clone();

    // The echo canceller's reference signal. Owned by this callback for the
    // same reason the capture path is owned by its own: it carries framing
    // state across calls.
    let mut render_path = voice.render_path(native_rate);

    let stream = device
        .build_output_stream(
            config,
            move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                fill_playback(data, &rx_buffer, &pb_started, pre_buffer_samples);

                // Show the canceller exactly what the speaker is about to play,
                // on every callback including the silent ones. A gap in this
                // stream reads to the canceller as a change in the microphone-
                // to-speaker delay and forces it to re-converge, which is
                // audible as a burst of echo.
                render_path.analyze(data);
            },
            |err| log::error!("Audio output error: {}", err),
            None,
        )
        .map_err(|e| Error::device(format!("Failed to build output stream: {}", e)))?;

    stream
        .play()
        .map_err(|e| Error::device(format!("Failed to start output: {}", e)))?;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| Error::device(format!("Failed to create runtime: {}", e)))?;

    rt.block_on(async {
        use crate::jitter::{JitterBuffer, JitterConfig, JitterMode};

        let mut buf = [0u8; 2048];
        let mut last_transit: Option<i64> = None;
        // Payload types other than the audio one that have shown up, so each
        // is logged once rather than per packet.
        let mut other_pts_seen: std::collections::HashSet<u8> = std::collections::HashSet::new();

        // Jitter buffer: 40ms target delay, adapts between 20-150ms
        let jitter_config = JitterConfig {
            mode: JitterMode::Adaptive {
                target_ms: 40,
                min_ms: 20,
                max_ms: 150,
            },
            // The RTP media clock, which for Opus is 48 kHz — not the 8 kHz
            // the decode pipeline processes at. With the processing rate here
            // the jitter buffer mis-timed every Opus packet by 6x.
            clock_rate: rtp_clock,
            max_packets: 50,
        };
        let mut jitter_buf = JitterBuffer::new(jitter_config);

        // Playout interval: pop from jitter buffer every 20ms
        let mut playout_interval = tokio::time::interval(std::time::Duration::from_millis(20));
        playout_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        // Persistent resampler: maintains state across frames for glitch-free
        // audio. Chunked at one packet of PCM at the codec rate (160 at
        // 8 kHz, 960 for Opus); a pass-through when the device already runs
        // at the codec rate.
        let mut rx_resampler = StreamResampler::new(codec_rate, native_rate, samples_per_packet);

        loop {
            if !running.load(Ordering::Relaxed) {
                break;
            }

            tokio::select! {
                // Receive RTP packets and push into jitter buffer
                recv = socket.recv_from(&mut buf) => {
                    match recv {
                        Ok((len, from_addr)) => {
                            let Some(rtp_data) =
                                rx_datagram(&mut buf[..len], from_addr, _srtp.as_ref(), &counters)
                            else {
                                continue;
                            };
                            let Some(header) = RtpView::parse(rtp_data) else {
                                continue;
                            };
                            let payload = header.payload;
                            let expected_pt = payload_type.load(Ordering::Relaxed);
                            let audio = header.payload_type == expected_pt;
                            counters.record_received(len as u64, header.sequence);
                            counters.record_quality(
                                header.ssrc,
                                header.sequence,
                                header.timestamp,
                                rtp_clock,
                                audio,
                            );

                            // A corrupt or unauthenticated packet must never
                            // determine where subsequent microphone audio goes.
                            if audio && let Ok(mut lr) = learned_remote.lock() && lr.is_none() {
                                log::info!("Comedia: learned remote RTP address {}", from_addr);
                                *lr = Some(from_addr);
                            }

                            // Jitter calculation
                            {
                                let ts = header.timestamp;
                                let arrival = std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .unwrap_or_default()
                                    .as_micros() as i64;
                                // Microseconds per RTP tick: 125 at 8 kHz,
                                // but ~20.8 at Opus's 48 kHz clock.
                                let usec_per_tick = 1_000_000 / i64::from(rtp_clock);
                                let transit = arrival - (ts as i64 * usec_per_tick);
                                if let Some(prev) = last_transit {
                                    let d = (transit - prev).unsigned_abs();
                                    counters.update_jitter(d);
                                }
                                last_transit = Some(transit);
                            }

                            // Push into jitter buffer instead of decoding immediately
                            {
                                // Only the negotiated audio payload type goes
                                // to the decoder. A peer's telephone-event
                                // (DTMF) and comfort-noise packets share the
                                // stream; handed to libopus they are "invalid
                                // packet" errors, and to G.711 a burst of
                                // noise. The jitter buffer treats the skipped
                                // sequence numbers as loss and conceals them.
                                if !is_audio_payload(header.payload_type, expected_pt, &counters) {
                                    if other_pts_seen.insert(header.payload_type) {
                                        log::info!(
                                            "Audio RX: ignoring RTP payload type {} ({} bytes); audio is on {}",
                                            header.payload_type,
                                            payload.len(),
                                            expected_pt
                                        );
                                    }
                                    continue;
                                }
                                let s = header.sequence;
                                let t = header.timestamp;
                                jitter_buf.push(s, t, payload.to_vec());
                            }
                        }
                        Err(e) => {
                            log::error!("RTP recv error: {}", e);
                        }
                    }
                }

                // Playout timer: pop from jitter buffer every 20ms
                _ = playout_interval.tick() => {
                    let mut pcm = Vec::with_capacity(samples_per_packet);
                    if let Some(pkt) = jitter_buf.pop() {
                        // Decode the payload (empty payload = loss concealment)
                        if pkt.payload.is_empty() {
                            // Packet loss. The codec conceals it: Opus
                            // rebuilds the frame from the FEC copy in the
                            // next packet when that has already arrived,
                            // or extrapolates; the plain codecs fill silence.
                            let next = jitter_buf.peek_next().map(|p| p.payload.as_slice());
                            decoder.conceal_loss(samples_per_packet, next, &mut pcm);
                        } else {
                            decoder.decode(&pkt.payload, &mut pcm);
                            if pcm.is_empty() {
                                let failures = counters.record_decode_failure();
                                if crate::rtp::log_milestone(failures) {
                                    log::warn!(
                                        "Audio RX: {} packet(s) of {} did not decode ({} bytes this one)",
                                        failures,
                                        codec_type,
                                        pkt.payload.len()
                                    );
                                }
                            } else {
                                counters.record_decoded(&pcm);
                            }
                        }
                    } else {
                        // Nothing arrived. If the sender paused with comfort
                        // noise (G.729 Annex B) the codec continues it; other
                        // codecs produce nothing and the device plays silence.
                        decoder.comfort_noise(samples_per_packet, &mut pcm);
                    }
                    filter.process(&mut pcm, codec_rate, samples_per_packet);
                    // Live-caption tap: one frame per playout tick, silence
                    // when the codec produced nothing, so a listener keeps
                    // time through pauses. Before the local tone is mixed in,
                    // so captions never transcribe the consent beep. One atomic
                    // load when unused.
                    publish_playout_tick(&tap, codec_rate, &pcm, samples_per_packet);

                    // The injected tone goes to the speaker and the recording. This
                    // is the playout timer's frame, so the tone is paced by the
                    // clock, not by packets: it plays through hold, one-way audio
                    // and DTX gaps.
                    mix_local_tone(&mut tone, samples_per_packet, &mut pcm);
                    if !pcm.is_empty() {

                        // Record RX audio if recording is active
                        if let Ok(handle) = recorder_handle.lock()
                            && let Some(ref rec) = *handle {
                                rec.add_samples(&pcm);
                            }

                        let f32_samples = i16_to_f32(&pcm);
                        // Calculate RX audio level (RMS) for level meter
                        if !f32_samples.is_empty() {
                            let rms: f32 = (f32_samples.iter().map(|s| s * s).sum::<f32>()
                                / f32_samples.len() as f32)
                                .sqrt();
                            rx_level.store(rms.to_bits(), Ordering::Relaxed);
                        }
                        let resampled = rx_resampler.process(&f32_samples);

                        if let Ok(mut buffer) = sample_buffer.lock() {
                            if buffer.len() + resampled.len() > max_buffer_samples {
                                let excess = buffer.len() + resampled.len() - max_buffer_samples;
                                buffer.drain(..excess);
                                log::debug!("Audio RX: buffer overflow, drained {} samples", excess);
                            }
                            buffer.extend(resampled.iter());
                        }
                    }
                }
            }
        }
    });

    drop(stream);
    log_rx_summary(&counters);
    Ok(())
}

/// Mix the local copy of the injected tone into one playout frame.
///
/// Called once per playout tick, whether or not a packet arrived. A tick with
/// nothing decoded and no comfort noise yields an empty `pcm`; while a tone
/// plays it is made into a frame of silence first, so the tone is heard
/// through hold, one-way audio and DTX gaps alike. With no tone, `pcm` is left
/// as it is.
#[cfg(feature = "device")]
fn mix_local_tone(tone: &mut ToneConsumer, samples_per_packet: usize, pcm: &mut Vec<i16>) {
    if pcm.is_empty() && tone.is_active() {
        pcm.resize(samples_per_packet, 0);
    }
    tone.mix_into(pcm);
}

/// Feed the remote tap for one playout tick: the decoded audio, or a frame of
/// silence when the jitter buffer and the codec produced none.
#[cfg(feature = "device")]
fn publish_playout_tick(tap: &AudioTap, rate: u32, pcm: &[i16], samples_per_packet: usize) {
    if pcm.is_empty() {
        tap.publish_silence(rate, samples_per_packet);
    } else {
        tap.publish(rate, pcm);
    }
}

/// Interarrival jitter for an RTCP receiver report: the microsecond estimate
/// in RTP timestamp units (RFC 3550 §6.4.1), which is 125 µs per tick at
/// 8 kHz but ~20.8 µs at Opus's 48 kHz clock.
fn rtcp_jitter_ticks(jitter_us: u64, clock_rate: u32) -> u32 {
    (jitter_us * u64::from(clock_rate) / 1_000_000) as u32
}

#[allow(clippy::too_many_arguments)]
async fn run_rtcp(
    socket: Arc<UdpSocket>,
    remote_addr: SocketAddr,
    ssrc: u32,
    clock_rate: u32,
    tx_ts: Arc<AtomicU32>,
    running: Arc<AtomicBool>,
    counters: RtpCounters,
    _tx_srtp: Option<SharedSrtp>,
    _rx_srtp: Option<SharedSrtp>,
) {
    const REPORT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
    let mut remote_ssrc: u32 = 0;
    // The far end's last SR: the middle of its NTP time and when it came,
    // echoed in our RR so the far end can work out the round trip.
    let mut last_remote_sr: Option<(u32, std::time::Instant)> = None;
    let mut buf = [0u8; 1500];
    let mut next_report = tokio::time::Instant::now() + REPORT_INTERVAL;

    while running.load(Ordering::Relaxed) {
        // Read RTCP the whole time, not only in a moment after each report:
        // the far end's reports carry its view of our stream and the round
        // trip, and a 50 ms window every 5 s missed nearly all of them.
        // The timer and the socket are separate outcomes: a receive error
        // is not a report being due. On Windows an ICMP port-unreachable
        // (a far end with no RTCP port) makes the next receive fail with
        // WSAECONNRESET; read as the timer, each report drew the next at
        // once, a send loop that also pushed the real schedule away.
        let received = tokio::select! {
            () = tokio::time::sleep_until(next_report) => None,
            recv = socket.recv_from(&mut buf) => Some(recv),
        };
        if !running.load(Ordering::Relaxed) {
            break;
        }

        if let Some(recv) = received {
            let Ok((len, _)) = recv else {
                // Transient or not, wait a moment rather than spin on a
                // socket that keeps failing.
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                continue;
            };
            #[cfg(feature = "srtp")]
            let rtcp_data: Vec<u8> = if let Some(ref srtp_ctx) = _rx_srtp {
                // A packet that does not authenticate is not read: its bytes
                // are ciphertext, and an "LSR" from them would be echoed.
                match srtp_ctx.lock() {
                    Ok(mut ctx) => match ctx.unprotect_rtcp(&buf[..len]) {
                        Ok(plain) => plain,
                        Err(_) => continue,
                    },
                    Err(_) => continue,
                }
            } else {
                buf[..len].to_vec()
            };

            #[cfg(not(feature = "srtp"))]
            let rtcp_data: Vec<u8> = buf[..len].to_vec();

            if rtcp_data.len() >= 8 && (rtcp_data[1] == 200 || rtcp_data[1] == 201) {
                remote_ssrc =
                    u32::from_be_bytes([rtcp_data[4], rtcp_data[5], rtcp_data[6], rtcp_data[7]]);
            }
            let arrival = crate::rtp::ntp_middle_32(std::time::SystemTime::now());
            let reports = crate::rtp::parse_rtcp_reports(&rtcp_data);
            if let Some(&(_, ntp_mid)) = reports.sender_reports.last() {
                last_remote_sr = Some((ntp_mid, std::time::Instant::now()));
            }
            if let Some(report) = remote_report_on(ssrc, clock_rate, arrival, &reports) {
                counters.record_remote_report(report);
            }
            continue;
        }

        next_report += REPORT_INTERVAL;

        // Send Sender Report. The RTP timestamp is the stream's own counter
        // — the value the next audio packet will carry — so the receiver can
        // line the NTP time up with it on the codec's clock.
        let stats = counters.snapshot();
        let sr = build_rtcp_sr(
            ssrc,
            stats.packets_sent as u32,
            stats.bytes_sent as u32,
            tx_ts.load(Ordering::Relaxed),
        );

        #[cfg(feature = "srtp")]
        let Some(sr_to_send) = protect_for_send(_tx_srtp.as_ref(), sr, seal_rtcp) else {
            continue;
        };

        #[cfg(not(feature = "srtp"))]
        let sr_to_send = sr;

        let _ = socket.send_to(&sr_to_send, remote_addr).await;

        // Send Receiver Report if we know remote SSRC
        if remote_ssrc != 0 {
            let received = stats.packets_received;
            let expected = counters.expected_packets.load(Ordering::Relaxed);
            let lost = expected.saturating_sub(received);
            // checked_div rather than a guarded divide: clippy's
            // manual_checked_ops flags the latter, and this says the same
            // thing — no expected packets means no measurable loss.
            #[allow(clippy::cast_possible_truncation)]
            let loss_fraction = (lost * 256).checked_div(expected).unwrap_or(0) as u8;
            let (lsr, dlsr) =
                last_remote_sr.map_or((0, 0), |(ntp_mid, at)| (ntp_mid, dlsr_units(at.elapsed())));
            let rr = build_rtcp_rr_with_timing(
                ssrc,
                remote_ssrc,
                loss_fraction,
                lost as u32,
                counters.highest_seq.load(Ordering::Relaxed),
                rtcp_jitter_ticks(counters.jitter_us.load(Ordering::Relaxed), clock_rate),
                lsr,
                dlsr,
            );

            #[cfg(feature = "srtp")]
            let Some(rr_to_send) = protect_for_send(_tx_srtp.as_ref(), rr, seal_rtcp) else {
                continue;
            };

            #[cfg(not(feature = "srtp"))]
            let rr_to_send = rr;

            let _ = socket.send_to(&rr_to_send, remote_addr).await;
        }
    }
}

/// A delay in an RR's DLSR unit, 1/65536 s.
fn dlsr_units(delay: std::time::Duration) -> u32 {
    u32::try_from(delay.as_micros() * 65_536 / 1_000_000).unwrap_or(u32::MAX)
}

/// The far end's report on our stream (the block about `ssrc`) from one
/// RTCP datagram that arrived at `arrival` (NTP middle 32 bits), with its
/// jitter turned from `clock_rate` ticks into milliseconds.
fn remote_report_on(
    ssrc: u32,
    clock_rate: u32,
    arrival: u32,
    reports: &crate::rtp::RtcpReports,
) -> Option<crate::rtp::RemoteReport> {
    let (_, block) = reports.blocks.iter().rev().find(|(_, b)| b.ssrc == ssrc)?;
    Some(crate::rtp::RemoteReport {
        fraction_lost_percent: f64::from(block.fraction_lost) * 100.0 / 256.0,
        cumulative_lost: i64::from(block.cumulative_lost),
        jitter_ms: f64::from(block.jitter) * 1000.0 / f64::from(clock_rate.max(1)),
        rtt_ms: block
            .round_trip(arrival)
            .map(|rtt| rtt.as_secs_f64() * 1000.0)
            // A round trip over ten seconds is a stale or garbled block.
            .filter(|ms| *ms < 10_000.0),
        age_ms: 0,
    })
}

/// One datagram read from the RTP socket, through SRTP when the session has
/// it: the plain RTP packet, or `None` when it was dropped. Every datagram is
/// counted, and every drop by its reason, in `counters`; the first drop of
/// each kind, and then only now and again, is logged at warn. Keys are never
/// logged.
#[cfg(feature = "device")]
fn rx_datagram<'a>(
    datagram: &'a mut [u8],
    from: SocketAddr,
    srtp: Option<&SharedSrtp>,
    counters: &RtpCounters,
) -> Option<&'a [u8]> {
    counters.record_datagram(from);
    #[cfg(feature = "srtp")]
    if let Some(ctx) = srtp {
        let Ok(mut ctx) = ctx.lock() else {
            counters.record_srtp_auth_failure();
            return None;
        };
        let wire_len = datagram.len();
        return match ctx.unprotect_rtp_in_place(datagram) {
            Ok(plain) => {
                if counters.packets_received.load(Ordering::Relaxed) == 0 {
                    log::info!(
                        "SRTP RX: first packet from {} unprotected ({} bytes, {} decrypted)",
                        from,
                        wire_len,
                        plain.len()
                    );
                }
                Some(plain)
            }
            Err(Error::SrtpReplay) => {
                let n = counters.record_srtp_replay();
                if crate::rtp::log_milestone(n) {
                    log::warn!(
                        "SRTP RX: {n} replayed or stale packet(s) dropped, last from {from}"
                    );
                }
                None
            }
            Err(e) => {
                let n = counters.record_srtp_auth_failure();
                if crate::rtp::log_milestone(n) {
                    log::warn!(
                        "SRTP RX: {n} packet(s) from {from} dropped ({e}); the far end is \
                         not encrypting with the key its SDP gave us"
                    );
                }
                None
            }
        };
    }
    #[cfg(not(feature = "srtp"))]
    let _ = srtp;
    Some(datagram)
}

/// Whether a packet with payload type `pt` is the session's audio
/// (`expected`). Anything else is counted, by type, in `counters`.
#[cfg(feature = "device")]
fn is_audio_payload(pt: u8, expected: u8, counters: &RtpCounters) -> bool {
    if pt == expected {
        return true;
    }
    counters.record_other_payload_type(pt);
    false
}

/// What became of everything the session received, logged as it ends: the
/// one line that tells "nothing arrived" from "it did not authenticate",
/// "it was on another payload type", "it did not decode" and "it was
/// silence".
#[cfg(feature = "device")]
fn log_rx_summary(counters: &RtpCounters) {
    let stats = counters.snapshot();
    let rx = &stats.rx;
    log::info!(
        "Audio RX summary: {} datagrams (last from {}), {} SRTP auth failures, {} replays, \
         {} RTP packets, {} on another payload type (last {}), {} decoded ({} silent), \
         {} decode failures",
        rx.datagrams,
        rx.last_source
            .map_or_else(|| "nowhere".to_string(), |a| a.to_string()),
        rx.srtp_auth_failures,
        rx.srtp_replays,
        stats.packets_received,
        rx.other_payload_type,
        rx.last_other_payload_type
            .map_or_else(|| "none".to_string(), |pt| pt.to_string()),
        rx.decoded_frames,
        rx.silent_frames,
        rx.decode_failures,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(not(feature = "device"))]
    use crate::codec::{create_decoder, create_encoder};
    use std::net::{IpAddr, Ipv4Addr};

    #[cfg(feature = "srtp")]
    #[test]
    fn protection_failure_drops_rtp_and_rtcp_without_a_plaintext_fallback() {
        let (outbound, key) = SrtpContext::generate().unwrap();
        let mut peer = SrtpContext::from_base64(&key).unwrap();
        let ctx = Arc::new(std::sync::Mutex::new(outbound));
        let audio = crate::rtp::RtpPacket::simple(101, 17, 160, 7, vec![1, 10, 0, 160]).to_bytes();
        let report = build_rtcp_sr(7, 1, 4, 160);

        // A session explicitly constructed without crypto is still plain.
        assert_eq!(
            protect_for_send(None, audio.clone(), seal_rtp),
            Some(audio.clone())
        );
        assert_eq!(
            protect_for_send(None, report.clone(), seal_rtcp),
            Some(report.clone())
        );
        let sent = protect_for_send(Some(&ctx), audio.clone(), seal_rtp).unwrap();
        assert_ne!(sent, audio);
        assert_eq!(peer.unprotect_rtp(&sent).unwrap(), audio);
        let sent = protect_for_send(Some(&ctx), report.clone(), seal_rtcp).unwrap();
        assert_ne!(sent, report);
        assert_eq!(peer.unprotect_rtcp(&sent).unwrap(), report);

        assert!(protect_for_send(Some(&ctx), vec![0; 11], seal_rtp).is_none());
        assert!(protect_for_send(Some(&ctx), vec![0; 7], seal_rtcp).is_none());

        let damaged = ctx.clone();
        let failed = std::thread::spawn(move || {
            let _guard = damaged.lock().unwrap();
            panic!("simulate an interrupted context update");
        });
        assert!(failed.join().is_err());
        assert!(protect_for_send(Some(&ctx), audio.clone(), seal_rtp).is_none());
        assert!(protect_for_send(Some(&ctx), report, seal_rtcp).is_none());

        #[cfg(feature = "device")]
        {
            let counters = RtpCounters::new("pcmu");
            let source = "127.0.0.1:5004".parse().unwrap();
            assert_eq!(
                rx_datagram(&mut audio.clone(), source, Some(&ctx), &counters),
                None
            );
            assert_eq!(counters.rx_diagnostics().srtp_auth_failures, 1);
        }
    }

    #[test]
    fn test_codec_type_properties() {
        // Test that codec type constants are correct
        assert_eq!(CodecType::Pcmu.payload_type(), 0);
        assert_eq!(CodecType::Pcma.payload_type(), 8);
        assert_eq!(CodecType::Pcmu.clock_rate(), 8000);
        assert_eq!(CodecType::Pcmu.samples_per_frame(), 160);
    }

    /// Opus runs a 48 kHz RTP clock: its timestamp advances 960 ticks per
    /// 20 ms frame, not the 160 of an 8 kHz codec. The TX path and the RX
    /// jitter buffer both read these.
    #[cfg(feature = "opus")]
    #[test]
    fn opus_uses_a_48khz_rtp_clock() {
        assert_eq!(CodecType::Opus.clock_rate(), 48000);
        assert_eq!(CodecType::Opus.samples_per_frame(), 960);
    }

    /// DTMF durations are 20/40/60 ms in the event payload's clock units:
    /// 160/320/480 at the classic 8 kHz, six times that when the peer paired
    /// Opus with `telephone-event/48000`.
    #[test]
    fn dtmf_durations_scale_with_the_event_clock() {
        assert_eq!(dtmf_durations(8000), [160, 320, 480]);
        assert_eq!(dtmf_durations(48000), [960, 1920, 2880]);
        assert_eq!(dtmf_durations(16000), [320, 640, 960]);
    }

    /// The event timestamp is the audio timestamp when the clocks match, and
    /// is converted by the ratio of the rates when they do not.
    #[test]
    fn dtmf_event_timestamp_is_on_the_event_clock() {
        assert_eq!(dtmf_event_timestamp(12_345, 8000, 8000), 12_345);
        assert_eq!(dtmf_event_timestamp(12_345, 48000, 48000), 12_345);
        // Opus audio at 48 kHz, telephone-event negotiated at 8 kHz.
        assert_eq!(dtmf_event_timestamp(96_000, 48000, 8000), 16_000);
        // G.711 audio at 8 kHz, telephone-event at 48 kHz.
        assert_eq!(dtmf_event_timestamp(16_000, 8000, 48000), 96_000);
        // No overflow near the top of the u32 range.
        assert_eq!(
            dtmf_event_timestamp(u32::MAX, 8000, 48000),
            (u64::from(u32::MAX) * 6) as u32
        );
    }

    /// RTCP jitter is reported in RTP timestamp units of the codec's clock.
    #[test]
    fn rtcp_jitter_is_scaled_by_the_codec_clock() {
        // 1 ms of jitter: 8 ticks at 8 kHz, 48 at 48 kHz.
        assert_eq!(rtcp_jitter_ticks(1000, 8000), 8);
        assert_eq!(rtcp_jitter_ticks(1000, 48000), 48);
        assert_eq!(rtcp_jitter_ticks(125, 8000), 1);
        assert_eq!(rtcp_jitter_ticks(0, 48000), 0);
    }

    /// The far end's block about our SSRC becomes its view of our stream:
    /// loss in percent, jitter in ms on our clock, and the round trip. A
    /// block about another source is ignored.
    #[test]
    fn the_far_ends_report_on_our_stream_is_read() {
        let block = |ssrc| crate::rtp::ReportBlock {
            ssrc,
            fraction_lost: 64,
            cumulative_lost: 12,
            highest_seq: 1000,
            jitter: 480,
            last_sr: 0x0001_0000,
            delay_since_last_sr: 0x0000_8000,
        };
        let reports = crate::rtp::RtcpReports {
            sender_reports: vec![],
            blocks: vec![(9, block(0xAAAA)), (9, block(0xBBBB))],
        };
        let arrival = 0x0001_0000 + 0x0000_8000 + 3277;
        let got = remote_report_on(0xAAAA, 48_000, arrival, &reports).unwrap();
        assert!((got.fraction_lost_percent - 25.0).abs() < 1e-9);
        assert_eq!(got.cumulative_lost, 12);
        assert!((got.jitter_ms - 10.0).abs() < 1e-9);
        assert!((got.rtt_ms.unwrap() - 50.0).abs() < 0.1, "{:?}", got.rtt_ms);
        assert!(remote_report_on(0xCCCC, 48_000, arrival, &reports).is_none());
        assert_eq!(dlsr_units(std::time::Duration::from_millis(500)), 0x8000);
    }

    /// A telephone-event packet is a 12-byte RTP header plus the 4-byte event.
    /// The marker bit flags the first packet of the tone; the end flag the
    /// last; and the sequence continues the stream it is handed.
    #[test]
    fn telephone_event_packet_has_the_rfc4733_shape() {
        // event 5, seq 100, ts 0x11223344, ssrc 0xDEADBEEF, first packet.
        let pkt = telephone_event_packet(101, 100, 0x11223344, 0xDEADBEEF, 5, 10, true, false, 160);
        assert_eq!(pkt.len(), 16);
        // Marker bit set, payload type 101.
        assert_eq!(pkt[1], 0x80 | 0x65); // marker | PT 101
        assert_eq!(u16::from_be_bytes([pkt[2], pkt[3]]), 100);
        assert_eq!(
            u32::from_be_bytes([pkt[4], pkt[5], pkt[6], pkt[7]]),
            0x11223344
        );
        assert_eq!(
            u32::from_be_bytes([pkt[8], pkt[9], pkt[10], pkt[11]]),
            0xDEADBEEF
        );
        assert_eq!(pkt[12], 5); // event code
        assert_eq!(pkt[13], 10); // not end, volume 10
        assert_eq!(u16::from_be_bytes([pkt[14], pkt[15]]), 160);

        // The end packet sets the top bit of byte 13 and clears the marker.
        let end = telephone_event_packet(101, 101, 0x11223344, 0xDEADBEEF, 5, 10, false, true, 480);
        assert_eq!(end[1], 101); // no marker
        assert_eq!(end[13] & 0x80, 0x80); // end flag
        assert_eq!(u16::from_be_bytes([end[2], end[3]]), 101); // sequence continued
    }

    /// The same timestamp marks every packet of one event (its start time),
    /// while the sequence number advances — the property a receiver uses to
    /// group the event's packets.
    #[test]
    fn telephone_event_packets_share_a_timestamp_and_advance_the_sequence() {
        let ts = 0x0000_2000;
        let a = telephone_event_packet(101, 7, ts, 1, 3, 10, true, false, 160);
        let b = telephone_event_packet(101, 8, ts, 1, 3, 10, false, false, 320);
        assert_eq!(&a[4..8], &b[4..8], "same event timestamp");
        assert_ne!(&a[2..4], &b[2..4], "sequence advances");
    }

    /// A telephone-event packet survives SRTP protect/unprotect: on an
    /// encrypted call DTMF must go through the TX context, not the socket
    /// raw, or the far end's auth check drops every digit.
    #[cfg(feature = "srtp")]
    #[test]
    fn telephone_event_packet_round_trips_through_srtp() {
        let (mut tx, key) = crate::srtp::SrtpContext::generate().expect("generate");
        let mut rx = crate::srtp::SrtpContext::from_base64(&key).expect("rx ctx");
        let plain = telephone_event_packet(101, 42, 0x55, 0x99, 1, 10, true, false, 160);
        let protected = tx.protect_rtp(&plain).expect("protect");
        assert!(protected.len() > plain.len(), "SRTP adds an auth tag");
        let recovered = rx.unprotect_rtp(&protected).expect("unprotect");
        assert_eq!(recovered, plain);
    }

    #[tokio::test]
    async fn test_media_session_start_invalid_port() {
        // Try to bind to a privileged port (requires root)
        let remote = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 5000);
        let result = MediaSession::start(80, remote, CodecType::Pcmu).await;

        // Should fail on non-root systems
        // This tests error handling path
        if result.is_err() {
            assert!(matches!(result, Err(Error::Network(_))));
        }
    }

    /// A session keeps the voice processing it was started with, whatever the
    /// process-wide default says, so concurrent calls can differ.
    #[tokio::test]
    async fn a_session_uses_the_voice_config_it_was_started_with() {
        use crate::audio_proc::VoiceProcessorConfig;
        let port = MediaSession::allocate_port().await.unwrap();
        let remote = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 5000);
        let wanted = VoiceProcessorConfig::telephony_agent();
        match MediaSession::start_with(port, remote, CodecType::Pcmu, wanted).await {
            Ok(session) => {
                assert_eq!(session.voice_processing_config(), wanted);
                session.stop();
            }
            Err(e) => assert!(
                matches!(e, Error::Device(_) | Error::Network(_)),
                "unexpected error: {e:?}"
            ),
        }
    }

    #[cfg(feature = "device")]
    async fn session_for_tap_tests() -> Option<MediaSession> {
        let port = MediaSession::allocate_port().await.ok()?;
        let remote = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 5000);
        MediaSession::start(port, remote, CodecType::Pcmu)
            .await
            .ok()
    }

    /// Stopping the session ends a listener's stream, so a caption task
    /// waiting in `recv` does not hang past the call.
    #[cfg(feature = "device")]
    #[tokio::test]
    async fn stopping_a_session_ends_its_audio_tap_streams() {
        let Some(session) = session_for_tap_tests().await else {
            return;
        };
        let mut remote = session.subscribe_audio_tap(AudioTapSource::Remote, 4);
        let mut mic = session.subscribe_audio_tap(AudioTapSource::Microphone, 4);
        session.stop();
        for rx in [&mut remote, &mut mic] {
            let ended = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
                .await
                .expect("recv hung after stop");
            assert!(ended.is_none());
        }
    }

    /// Subscribing to a session that has already stopped gives a stream that
    /// is already over rather than one that waits forever.
    #[cfg(feature = "device")]
    #[tokio::test]
    async fn a_tap_subscribed_after_stop_is_already_ended() {
        let Some(session) = session_for_tap_tests().await else {
            return;
        };
        session.stop();
        let mut rx = session.subscribe_audio_tap(AudioTapSource::Remote, 4);
        let ended = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("recv hung");
        assert!(ended.is_none());
    }

    /// The two sources are independent: unsubscribing one leaves the other
    /// delivering what its own thread publishes.
    #[cfg(feature = "device")]
    #[tokio::test]
    async fn the_two_audio_taps_are_independent() {
        let Some(session) = session_for_tap_tests().await else {
            return;
        };
        let mut remote = session.subscribe_audio_tap(AudioTapSource::Remote, 4);
        let mut mic = session.subscribe_audio_tap(AudioTapSource::Microphone, 4);
        session.unsubscribe_audio_tap(AudioTapSource::Remote);
        session.tap(AudioTapSource::Remote).publish(8000, &[1; 160]);
        session
            .tap(AudioTapSource::Microphone)
            .publish(8000, &[2; 160]);

        assert!(remote.try_recv().is_err());
        assert!(matches!(
            remote.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)
        ));
        assert_eq!(mic.try_recv().expect("mic frame").samples[0], 2);
        session.stop();
    }

    /// A tick where nothing was decoded still gives the listener a frame.
    #[cfg(feature = "device")]
    #[test]
    fn an_empty_playout_tick_publishes_silence_to_the_tap() {
        let tap = AudioTap::new();
        let mut rx = tap.subscribe(4);
        publish_playout_tick(&tap, 8000, &[], 160);
        publish_playout_tick(&tap, 8000, &[5; 160], 160);
        let silent = rx.try_recv().expect("silent frame");
        assert_eq!((silent.index, silent.samples), (0, vec![0; 160]));
        let voiced = rx.try_recv().expect("voiced frame");
        assert_eq!((voiced.index, voiced.samples[0]), (1, 5));
    }

    /// Starts a session, which spawns the capture and playback threads.
    ///
    /// This is the test that exposed the cpal enumerator lifetime bug: those
    /// threads are the first to touch audio, and when they exited they took
    /// COM's apartment with them. See `device::prime_device_enumerator`.
    #[tokio::test]
    async fn test_media_session_basic_creation() {
        // Use a random high port to avoid conflicts
        let port = 50000 + (rand::random::<u16>() % 10000);
        let remote = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 5000);

        // This will fail in CI without audio devices, but tests the creation path
        let result = MediaSession::start(port, remote, CodecType::Pcmu).await;

        // In environments without audio, this fails at device setup
        // In environments with audio, it succeeds
        // Either way, we're testing the code path
        match result {
            Ok(session) => {
                // Session created successfully
                assert!(!session.is_muted());
                session.stop();
            }
            Err(e) => {
                // Expected on CI without audio devices
                assert!(
                    matches!(e, Error::Device(_)) || matches!(e, Error::Network(_)),
                    "Unexpected error type: {:?}",
                    e
                );
            }
        }
    }

    #[test]
    fn test_rtp_counters_initialization() {
        let counters = RtpCounters::new("PCMU");
        let stats = counters.snapshot();

        assert_eq!(stats.packets_sent, 0);
        assert_eq!(stats.bytes_sent, 0);
        assert_eq!(stats.packets_received, 0);
        assert_eq!(stats.packets_lost, 0);
    }

    #[test]
    fn test_socket_addr_creation() {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 100)), 5060);
        assert_eq!(addr.port(), 5060);
        assert_eq!(addr.ip(), IpAddr::V4(Ipv4Addr::new(192, 168, 1, 100)));
    }

    #[test]
    fn test_create_encoder_decoder() {
        // Test encoder creation
        let encoder = create_encoder(CodecType::Pcmu);
        assert!(encoder.is_ok());

        let encoder = create_encoder(CodecType::Pcma);
        assert!(encoder.is_ok());

        // Test decoder creation
        let decoder = create_decoder(CodecType::Pcmu);
        assert!(decoder.is_ok());

        let decoder = create_decoder(CodecType::Pcma);
        assert!(decoder.is_ok());
    }

    #[cfg(feature = "srtp")]
    #[test]
    fn test_srtp_context_for_session() {
        use crate::srtp::SrtpContext;

        let (_ctx, key) = SrtpContext::generate().unwrap();
        assert_ne!(key, "");

        // Context should be able to protect/unprotect
        let mut test_rtp = vec![
            0x80, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0xA0, 0x12, 0x34, 0x56, 0x78,
        ];
        test_rtp.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);

        let mut ctx_clone = SrtpContext::from_base64(&key).unwrap();
        let protected = ctx_clone.protect_rtp(&test_rtp);
        assert!(protected.is_ok());
    }
}

#[cfg(all(test, feature = "device"))]
mod tx_encoder_tests {
    use super::*;
    use crate::codec::create_encoder_with_dtx;
    use crate::rtp::RtpHeader;

    fn tone(n: usize) -> Vec<i16> {
        (0..160)
            .map(|i| ((((n * 160 + i) as f64) * 0.35).sin() * 8000.0) as i16)
            .collect()
    }

    fn run(dtx: bool, frames: &[Vec<i16>]) -> Vec<(usize, RtpHeader, usize)> {
        let mut tx = TxEncoder {
            encoder: create_encoder_with_dtx(CodecType::G729, dtx).unwrap(),
            scratch: Vec::new(),
            audio_end: None,
        };
        let (seq, ts) = (AtomicU16::new(7), AtomicU32::new(1000));
        let mut sent = Vec::new();
        for (n, pcm) in frames.iter().enumerate() {
            for (s, bytes) in tx.packets(pcm, &seq, &ts, 160, 18, 42) {
                let h = RtpHeader::parse(&bytes).unwrap();
                assert_eq!(h.sequence, s);
                sent.push((n, h, bytes.len() - 12));
            }
        }
        assert_eq!(ts.load(Ordering::Relaxed), 1000 + 160 * frames.len() as u32);
        sent
    }

    fn talk_pause_talk() -> Vec<Vec<i16>> {
        (0..150)
            .map(|n| {
                if (40..110).contains(&n) {
                    vec![0; 160]
                } else {
                    tone(n)
                }
            })
            .collect()
    }

    #[test]
    fn without_dtx_every_packet_is_sent_unmarked() {
        let sent = run(false, &talk_pause_talk());
        assert_eq!(sent.len(), 150);
        for (n, h, len) in &sent {
            assert_eq!(
                (h.timestamp, *len, h.marker),
                (1000 + 160 * *n as u32, 20, false)
            );
        }
    }

    #[test]
    fn with_dtx_a_pause_is_skipped_and_the_next_talkspurt_marked() {
        let sent = run(true, &talk_pause_talk());
        assert!(sent.len() < 100, "{} packets", sent.len());
        for pair in sent.windows(2) {
            assert_eq!(pair[1].1.sequence, pair[0].1.sequence.wrapping_add(1));
        }
        let resumed = sent
            .iter()
            .find(|(n, _, len)| *n >= 110 && *len == 20)
            .unwrap();
        assert!(resumed.1.marker);
        assert_eq!(resumed.1.timestamp, 1000 + 160 * resumed.0 as u32);
    }
}

/// The injected tone on the transmit path: mixed into each frame after
/// capture processing and before encoding, so it survives the codec and SRTP.
#[cfg(all(test, feature = "device", feature = "srtp"))]
mod tone_tx_tests {
    use super::*;
    use crate::codec::{create_decoder, create_encoder_with_dtx};
    use crate::srtp::SrtpContext;
    use std::time::Duration;

    /// Twenty 20 ms frames of silence, with a 200 ms tone from frame 5 on.
    const FRAMES: usize = 20;
    const TONE_FRAMES: std::ops::Range<usize> = 5..15;

    /// Send `FRAMES` frames of silence on `codec` under SRTP, the tone
    /// injected as the capture callback does it, and return the decoded
    /// loudness (RMS) of what the far end plays for each frame.
    fn far_end_rms(codec: CodecType) -> Vec<f64> {
        let (mut tx_srtp, key) = SrtpContext::generate().expect("generate");
        let mut rx_srtp = SrtpContext::from_base64(&key).expect("rx context");
        let tone = ToneInjector::new();
        let mut outgoing = tone.consumer();
        let mut tx = TxEncoder {
            encoder: create_encoder_with_dtx(codec, false).unwrap(),
            scratch: Vec::new(),
            audio_end: None,
        };
        let mut decoder = create_decoder(codec).unwrap();
        let (seq, ts) = (AtomicU16::new(1), AtomicU32::new(0));
        let stride = codec.rtp_ticks_per_packet();
        let mut rms = Vec::with_capacity(FRAMES);
        for n in 0..FRAMES {
            if n == TONE_FRAMES.start {
                tone.play(
                    ToneSpec::new(1400.0, Duration::from_millis(200), -15.0),
                    codec.pcm_rate(),
                )
                .expect("play");
            }
            let mut pcm = vec![0i16; codec.pcm_samples_per_packet()];
            outgoing.mix_into(&mut pcm);
            let mut decoded = Vec::new();
            for (_, bytes) in tx.packets(&pcm, &seq, &ts, stride, codec.payload_type(), 42) {
                let protected = tx_srtp.protect_rtp(&bytes).expect("protect");
                let plain = rx_srtp.unprotect_rtp(&protected).expect("unprotect");
                let header = RtpHeader::parse(&plain).expect("header");
                decoder.decode(&plain[header.header_length()..], &mut decoded);
            }
            let energy: f64 = decoded.iter().map(|s| f64::from(*s).powi(2)).sum();
            rms.push((energy / decoded.len().max(1) as f64).sqrt());
        }
        rms
    }

    /// Full-length tone frames must be loud at the far end, and silent frames
    /// silent. The frames at either edge of the tone are skipped: their fades
    /// and the codec's own delay make them quieter.
    fn assert_tone_heard(codec: CodecType) {
        let rms = far_end_rms(codec);
        for (n, level) in rms.iter().enumerate() {
            if (7..13).contains(&n) {
                assert!(*level > 2000.0, "{codec:?} frame {n}: rms {level:.0}");
            } else if n < 4 || n > 16 {
                assert!(*level < 300.0, "{codec:?} frame {n}: rms {level:.0}");
            }
        }
    }

    #[test]
    fn the_tone_reaches_the_far_end_on_pcmu_under_srtp() {
        assert_tone_heard(CodecType::Pcmu);
    }

    #[test]
    fn the_tone_reaches_the_far_end_on_pcma_under_srtp() {
        assert_tone_heard(CodecType::Pcma);
    }

    #[test]
    fn the_tone_reaches_the_far_end_on_g722_under_srtp() {
        assert_tone_heard(CodecType::G722);
    }

    #[cfg(feature = "opus")]
    #[test]
    fn the_tone_reaches_the_far_end_on_opus_under_srtp() {
        assert_tone_heard(CodecType::Opus);
    }

    /// Muted, the far end hears only the keepalive's silence. With DTX on,
    /// silence is not sent at all, so a tone has to be mixed in before the
    /// encoder sees the frame or it never leaves the machine.
    #[test]
    fn a_muted_frame_with_the_tone_is_sent_under_dtx() {
        let sent = |mut tone: Option<&mut ToneConsumer>| {
            let mut tx = TxEncoder {
                encoder: create_encoder_with_dtx(CodecType::G729, true).unwrap(),
                scratch: Vec::new(),
                audio_end: None,
            };
            let (seq, ts) = (AtomicU16::new(1), AtomicU32::new(0));
            let mut count = 0;
            for _ in 0..10 {
                let mut silence = vec![0i16; 160];
                if let Some(tone) = tone.as_deref_mut() {
                    tone.mix_into(&mut silence);
                }
                count += tx.packets(&silence, &seq, &ts, 160, 18, 42).len();
            }
            count
        };
        let tone = ToneInjector::new();
        let mut keepalive = tone.consumer();
        tone.play(
            ToneSpec::new(1400.0, Duration::from_millis(200), -15.0),
            8000,
        )
        .unwrap();
        assert_eq!(sent(Some(&mut keepalive)), 10, "every tone frame is sent");
        assert!(sent(None) < 10, "silent frames are suppressed by DTX");
    }
}

/// The local copy of the injected tone, mixed into each playout frame.
#[cfg(all(test, feature = "device"))]
mod tone_rx_tests {
    use super::*;
    use std::time::Duration;

    /// Run `ticks` playout ticks that decode nothing, as during hold,
    /// one-way audio or a DTX gap, and return what is played.
    fn silent_ticks(tone: &mut ToneConsumer, ticks: usize) -> Vec<i16> {
        let mut played = Vec::new();
        for _ in 0..ticks {
            let mut pcm: Vec<i16> = Vec::with_capacity(160);
            mix_local_tone(tone, 160, &mut pcm);
            played.extend_from_slice(&pcm);
        }
        played
    }

    #[test]
    fn the_tone_plays_through_ticks_with_no_packets() {
        let injector = ToneInjector::new();
        let mut local = injector.consumer();
        let spec = ToneSpec::new(1000.0, Duration::from_millis(200), -15.0);
        injector.play(spec, 8000).unwrap();
        let played = silent_ticks(&mut local, 10);
        assert_eq!(played.len(), 1600, "a frame per tick, no packets needed");
        assert!(played.iter().any(|s| *s > 4000), "the tone is audible");
        // Then it is over: the idle ticks make no frame at all.
        assert_eq!(silent_ticks(&mut local, 5).len(), 0);
    }

    #[test]
    fn the_tone_is_added_to_decoded_audio() {
        let injector = ToneInjector::new();
        let mut local = injector.consumer();
        injector
            .play(
                ToneSpec::new(1000.0, Duration::from_millis(200), -15.0),
                8000,
            )
            .unwrap();
        let mut pcm = vec![100i16; 160];
        mix_local_tone(&mut local, 160, &mut pcm);
        assert_eq!(pcm.len(), 160);
        assert!(pcm.iter().any(|s| *s > 1000));
    }

    #[test]
    fn without_a_tone_the_frame_is_untouched() {
        let injector = ToneInjector::new();
        let mut local = injector.consumer();
        let mut empty: Vec<i16> = Vec::new();
        mix_local_tone(&mut local, 160, &mut empty);
        assert_eq!(empty.len(), 0);
        let mut decoded = vec![7i16; 160];
        mix_local_tone(&mut local, 160, &mut decoded);
        assert!(decoded.iter().all(|s| *s == 7));
    }

    #[test]
    fn a_repeating_tone_keeps_sounding_through_a_long_gap() {
        let injector = ToneInjector::new();
        let mut local = injector.consumer();
        injector
            .play(
                ToneSpec::new(1000.0, Duration::from_millis(100), -15.0)
                    .repeating(Duration::from_millis(500)),
                8000,
            )
            .unwrap();
        // Three seconds of nothing from the far end: six beeps.
        let played = silent_ticks(&mut local, 150);
        let beeps = played
            .chunks(4000)
            .filter(|half_second| half_second.iter().any(|s| *s != 0))
            .count();
        assert_eq!(beeps, 6);
    }
}

/// The muted keepalive frame carries the tone to the far end and into the
/// recording's TX channel; the NAT punch frames carry neither.
#[cfg(all(test, feature = "device"))]
mod tone_keepalive_tests {
    use super::*;
    use crate::recorder::CallRecorder;
    use std::time::Duration;

    fn recorder_in_use(name: &str) -> (CallRecorder, std::path::PathBuf) {
        let path =
            std::env::temp_dir().join(format!("rtp-engine-{name}-{}.wav", rand::random::<u32>()));
        let recorder = CallRecorder::new(path.clone(), 8000);
        recorder.start();
        (recorder, path)
    }

    /// The TX (left) channel of a 16-bit stereo WAV written by the recorder.
    fn tx_channel(path: &std::path::Path) -> Vec<i16> {
        let bytes = std::fs::read(path).expect("wav");
        bytes[44..]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|frame| i16::from_le_bytes([frame[0], frame[1]]))
            .collect()
    }

    #[test]
    fn a_muted_frame_carrying_the_tone_is_recorded_on_the_tx_channel() {
        let (recorder, path) = recorder_in_use("tone-tx");
        let slot = std::sync::Mutex::new(Some(recorder.tx_handle()));
        let injector = ToneInjector::new();
        let mut keepalive = injector.consumer();
        injector
            .play(
                ToneSpec::new(1000.0, Duration::from_millis(100), -15.0),
                8000,
            )
            .unwrap();
        let mut sent = Vec::new();
        for _ in 0..10 {
            let mut frame = vec![7i16; 160];
            keepalive_frame(&mut frame, &mut keepalive, &slot);
            sent.extend(frame);
        }
        recorder.stop().expect("stop");
        let recorded = tx_channel(&path);
        let _ = std::fs::remove_file(&path);
        assert_eq!(recorded.len(), 800, "the five frames that carried the tone");
        assert!(recorded.iter().any(|s| s.abs() > 3000));
        assert_eq!(
            recorded[..],
            sent[..800],
            "the recording holds what was sent"
        );
    }

    #[test]
    fn plain_keepalive_silence_is_not_recorded() {
        let (recorder, path) = recorder_in_use("tone-none");
        let slot = std::sync::Mutex::new(Some(recorder.tx_handle()));
        let mut keepalive = ToneInjector::new().consumer();
        for _ in 0..5 {
            let mut frame = vec![7i16; 160];
            keepalive_frame(&mut frame, &mut keepalive, &slot);
            assert!(frame.iter().all(|s| *s == 0));
        }
        recorder.stop().expect("stop");
        assert!(!path.exists(), "nothing was recorded");
    }

    #[test]
    fn the_nat_punch_frames_are_silence_and_leave_the_tone_alone() {
        let injector = ToneInjector::new();
        let mut path = injector.consumer();
        injector
            .play(
                ToneSpec::new(1000.0, Duration::from_millis(100), -15.0),
                8000,
            )
            .unwrap();
        let mut frame = vec![7i16; 160];
        punch_frame(&mut frame);
        assert!(frame.iter().all(|s| *s == 0));
        // The tone is still whole for the path that carries it: it starts at
        // its first sample.
        let mut first = vec![0i16; 160];
        path.mix_into(&mut first);
        let mut fresh = injector.consumer();
        let mut expected = vec![0i16; 160];
        fresh.mix_into(&mut expected);
        assert_eq!(first, expected);
    }

    /// A plain RTP packet: version 2, `pt`, `seq`, fixed timestamp and SSRC.
    #[cfg(feature = "srtp")]
    fn plain_rtp(pt: u8, seq: u16) -> Vec<u8> {
        let mut p = crate::rtp::RtpHeader::new(pt, seq, 4_000, 0x5151_5151).to_bytes();
        p.extend_from_slice(&[0xAB; 40]);
        p
    }

    /// The case of no far-end audio with packets arriving: SRTP on another
    /// key. Every such datagram is counted and none reaches the decoder; the
    /// right key passes, and a replay is counted apart from a bad key.
    #[cfg(feature = "srtp")]
    #[test]
    fn datagrams_that_fail_srtp_are_counted_by_reason() {
        let (mut sender, key) = SrtpContext::generate().unwrap();
        let (_, other_key) = SrtpContext::generate().unwrap();
        let relay: SocketAddr = "203.0.113.5:10004".parse().unwrap();
        let counters = RtpCounters::new("opus");

        let wrong: SharedSrtp = Arc::new(std::sync::Mutex::new(
            SrtpContext::from_base64(&other_key).unwrap(),
        ));
        let mut first = sender.protect_rtp(&plain_rtp(111, 1)).unwrap();
        let mut duplicate = first.clone();
        assert!(rx_datagram(&mut first, relay, Some(&wrong), &counters).is_none());

        let right: SharedSrtp = Arc::new(std::sync::Mutex::new(
            SrtpContext::from_base64(&key).unwrap(),
        ));
        let plain = rx_datagram(&mut first, relay, Some(&right), &counters).expect("decrypted");
        assert_eq!(plain, plain_rtp(111, 1));
        assert!(rx_datagram(&mut duplicate, relay, Some(&right), &counters).is_none());

        let rx = counters.rx_diagnostics();
        assert_eq!(rx.datagrams, 3);
        assert_eq!(rx.srtp_auth_failures, 1);
        assert_eq!(rx.srtp_replays, 1);
        assert_eq!(rx.last_source, Some(relay));
    }

    /// Plain RTP passes through untouched and is counted as a datagram.
    #[cfg(feature = "srtp")]
    #[test]
    fn plain_rtp_datagrams_pass_and_are_counted() {
        let counters = RtpCounters::new("pcmu");
        let from: SocketAddr = "198.51.100.7:4000".parse().unwrap();
        let mut packet = plain_rtp(0, 9);
        let before = packet.clone();
        let ptr = packet.as_ptr();
        let plain = rx_datagram(&mut packet, from, None, &counters).unwrap();
        assert_eq!(plain, before);
        assert_eq!(plain.as_ptr(), ptr);
        assert_eq!(counters.rx_diagnostics().datagrams, 1);
    }

    /// Only the negotiated audio payload type is audio; anything else is
    /// counted with its type, so audio on an unexpected type shows up.
    #[test]
    fn packets_on_another_payload_type_are_counted() {
        let counters = RtpCounters::new("opus");
        assert!(is_audio_payload(111, 111, &counters));
        assert!(!is_audio_payload(96, 111, &counters));
        let rx = counters.rx_diagnostics();
        assert_eq!(rx.other_payload_type, 1);
        assert_eq!(rx.last_other_payload_type, Some(96));
    }
}
