![5060 Solutions · rtp-engine · Real-time media for Rust. Four 20 ms Opus packets and two pictures at 25 fps share an 80 ms timeline.](https://raw.githubusercontent.com/5060-Solutions/rtp-engine/main/assets/rtp-engine.svg)

[![crates.io](https://img.shields.io/crates/v/rtp-engine?color=0284c7&label=crates.io)](https://crates.io/crates/rtp-engine) [![API documentation](https://docs.rs/rtp-engine/badge.svg)](https://docs.rs/rtp-engine/latest/rtp_engine/) [![Build and test](https://github.com/5060-Solutions/rtp-engine/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/5060-Solutions/rtp-engine/actions/workflows/ci.yml) [![Rust 1.89 or newer](https://img.shields.io/badge/rustc-1.89%2B-1e405e)](https://github.com/5060-Solutions/rtp-engine/blob/main/Cargo.toml) [![MIT or Apache 2.0](https://img.shields.io/badge/license-MIT%20or%20Apache--2.0-25796e)](#license)

**rtp-engine** carries live audio and H.264 video over RTP. Give it a microphone and speaker, drive a server call with 20 ms PCM frames, or work directly with packets. Your application handles signaling, chooses the media route and negotiates codecs and keys.

[Quick start](#quick-start) · [Audio](#audio) · [Video](#video) · [Loss demo](#watch-a-stream-recover) · [Build options](#build-options) · [Troubleshooting](#troubleshooting) · [Upgrade guide](https://github.com/5060-Solutions/rtp-engine/blob/main/CHANGELOG.md)

- **Softphone** — [`MediaSession`][session] connects your microphone and speakers to the negotiated media address.
- **Voice bot or IVR** — [`MediaStream`][stream] sends and receives PCM on a Tokio UDP socket.
- **Custom transport** — [`StreamCore`][core] handles packets on your clock, with your own I/O and pacing.
- **H.264 endpoint** — [`H264Packetizer` and `H264Receiver`][video] move pictures between your encoder and decoder.

## Quick start

Try either example from a checkout. Both use synthetic media and run without an account, microphone or camera.

```sh
git clone https://github.com/5060-Solutions/rtp-engine.git
cd rtp-engine

# Two local UDP endpoints with fresh SRTP keys
cargo run --locked --no-default-features --features stream --example headless

# Reorder fragments, lose one, request a keyframe and recover
cargo run --locked --no-default-features --features video --example h264
```

See the source for [encrypted audio][audio-example] and [video recovery][video-example]. To try Opus, install [the native build tools](#build-options) and run the audio example with `--features stream,opus`.

### Add it to your project

```toml
[dependencies]
rtp-engine = "0.2"
```

The defaults include audio devices, Opus and SRTP support. For a server, use `rtp-engine = { version = "0.2", default-features = false, features = ["stream"] }`. For H.264 transport alone, replace `"stream"` with `"video"`.

### Build your first packet

A 20 ms G.722 frame contains **320 audio samples** but advances the RTP clock by **160 ticks**. This example encodes a frame, serializes it and decodes the received packet entirely in memory.

```rust
use rtp_engine::codec::{CodecType, create_decoder, create_encoder};
use rtp_engine::rtp::RtpPacket;

fn main() -> rtp_engine::Result<()> {
    let codec = CodecType::G722;
    let samples = vec![0_i16; codec.pcm_samples_per_packet()];
    let mut payload = Vec::new();
    create_encoder(codec)?.encode(&samples, &mut payload);

    // Fixed values for this example. Randomize them for a new stream.
    let packet = RtpPacket::simple(codec.payload_type(), 42, 8_000, 7, payload);
    let received = RtpPacket::parse(&packet.to_bytes()).unwrap();
    let mut pcm = Vec::new();
    create_decoder(codec)?.decode(&received.payload, &mut pcm);

    assert_eq!(pcm.len(), 320);
    assert_eq!(received.payload.len(), 160);
    assert_eq!(received.header.timestamp + codec.rtp_ticks_per_packet(), 8_160);
    Ok(())
}
```

## Audio

Use the codec's PCM rate for sample buffers and its RTP clock for timestamps. The engine sends mono audio in 20 ms packets. A G.729 packet normally holds two 10 ms codec frames.

| Codec | Payload type | PCM rate | Samples per packet | RTP clock | Ticks per packet |
| --- | ---: | ---: | ---: | ---: | ---: |
| G.711 μ-law / A-law | 0 / 8 | 8 kHz | 160 | 8 kHz | 160 |
| G.722 | 9 | 16 kHz | 320 | 8 kHz | 160 |
| G.729 Annex A | 18 | 8 kHz | 160 | 8 kHz | 160 |
| Opus | dynamic, defaults to 111 | 48 kHz | 960 | 48 kHz | 960 |

Use the negotiated payload type for dynamic codecs and telephone events. G.729 decodes Annex B comfort noise. Enable discontinuous transmission only when the peer agreed to it.

### Using audio devices

Reserve both ports **before** you advertise the RTP port in SDP. Keep [`RtpSockets`][sockets] alive during negotiation so another call cannot take either port. The function below starts plain RTP once your application has obtained consent and negotiated PCMU.

```rust
use rtp_engine::{CodecType, MediaSession, RtpSockets};
use std::net::SocketAddr;

fn start_audio(sockets: RtpSockets, peer: SocketAddr) -> rtp_engine::Result<MediaSession> {
    MediaSession::start_on_sockets(sockets, peer, CodecType::Pcmu)
}
```

Allocate the pair with `RtpSockets::allocate().await?` inside a Tokio runtime and advertise `sockets.port()`. Keep the returned session for the call. It supports mute, DTMF, tones, audio levels, PCM taps and stereo WAV recording. Obtain consent before tapping or recording audio. Call `session.stop()` on hang-up.

### Running without devices

A [`MediaStream`][stream] runs on your task. Pace `send_frame` every 20 ms and handle `recv_frame` events for audio, DTMF and timeouts. Each audio frame tells you whether it was received, concealed or generated as silence. The default jitter buffer starts at 40 ms and adapts between 20 and 120 ms.

Prefer your own event loop? [`StreamCore`][core] accepts datagrams through `ingest`, returns events from `playout` and hands you outgoing datagrams from `packetize`. You supply the time and the sockets.

### Protecting the call

The `srtp` feature provides SRTP and SRTCP with AES-CM-128 and HMAC-SHA1-80. **Enabling the feature alone leaves plain RTP sessions unencrypted.** Supply separate inbound and outbound [contexts][srtp] through `SrtpPair` or `MediaSession::start_on_sockets_with_srtp_keys_and_devices`. Exchange keys over authenticated, confidential signaling. Keep keys and SDP crypto attributes out of logs.

## Video

Enable `video` for [RFC 6184](https://www.rfc-editor.org/rfc/rfc6184) non-interleaved mode (`packetization-mode=1`). The application handles camera permission, encoding, decoding, congestion control, packet pacing and display. The engine works on encoded pictures.

1. **Send.** Pass one picture as raw NAL units or Annex B to `H264Packetizer`. Set the payload budget after reserving space for network, RTP and security headers. Small NAL units go in single packets. Larger ones use FU-A fragments.
2. **Receive.** Feed authenticated, decrypted RTP to `H264Receiver`. It accepts single NAL, STAP-A and FU-A packets and emits complete Annex B pictures. Use one receiver per SSRC. Supply elapsed time from one monotonic clock to both `push_rtp` and `poll`.
3. **Recover.** In-order packets proceed immediately. A gap can wait up to 32 packets or 30 ms when polled regularly. The receiver discards damaged pictures and waits for an IDR keyframe. When negotiated, `take_pli` provides a rate-limited [Picture Loss Indication](https://www.rfc-editor.org/rfc/rfc4585#section-6.3.1) to send over RTCP.
4. **Synchronize.** Derive 90 kHz timestamps from capture time with `video_timestamp`. Use `SenderClock` to map audio and video to NTP time from RTCP sender reports when they share a clock and CNAME.

A picture is bounded to 2 MiB including Annex B start codes, 1,024 NAL units and 4,096 packets. Supply the decoder's SPS and PPS in-band or through session negotiation. See the [video API][video] for timing and feedback details.

## Watch a stream recover

![At 24 fps, loss at frame 10 interrupts video for 14 frames. The next IDR at frame 24 restores the picture while Opus continues.](https://raw.githubusercontent.com/5060-Solutions/rtp-engine/main/assets/recovery.svg)

The [interop test][interop] runs a five-second 640 × 360 test pattern and a 440 Hz tone over separate loopback UDP sockets. FFmpeg supplies the encoded reference. One receiver gets every packet. A second loses a single FU-A fragment. A third receives repacketized pictures with adjacent packets swapped.

| Measured in a local run | Result |
| --- | --- |
| Normal video | All 120 decoded frame hashes matched the reference. |
| Simulated loss | The fragment was lost at frame 10. All 106 retained frames matched, including the next IDR at frame 24. |
| Concurrent Opus | All 251 payloads matched byte for byte, including the final padded packet. |

The missing 14 pictures span 583 ms at 24 fps. The test observes the keyframe request locally and waits for the scheduled IDR. A live encoder can respond earlier. End-to-end call latency depends on capture, network and playback conditions.

Run it with `ffmpeg` and `ffprobe` on your path and the libx264 and libopus encoders available. On macOS, set `RTP_TEST_VIDEOTOOLBOX=1` to use hardware H.264 encoding instead.

```sh
cargo test --locked --no-default-features --features video \
  --test ffmpeg_interop -- --ignored --nocapture
```

## Build options

The repository follows current **stable Rust** and tests the minimum compiler, **Rust 1.89**, separately. The crate uses the 2024 edition.

| Cargo feature | Default | What it enables | Build requirements |
| --- | :---: | --- | --- |
| Core | Always | RTP, RTCP, G.711, G.722, G.729, resampling, jitter buffering and STUN helpers | Rust |
| `g711` | Yes | Compatibility flag. G.711 remains available with defaults disabled. | Rust |
| `opus` | Yes | libopus built from source through `opusic-c` | CMake and a C compiler |
| `srtp` | Yes | SRTP and SRTCP contexts | Rust |
| `device` | Yes | CPAL input and output, audio taps | Platform audio libraries |
| `stream` | No | Headless streams and packet processing, includes `srtp` | Rust |
| `video` | No | H.264 RTP, RTCP feedback and sender timing | Rust |
| `audio-proc` | No | Desktop echo cancellation, noise suppression and gain control | C++ toolchain, Meson and Ninja |

**Linux** users building the defaults on Debian or Ubuntu can install `build-essential cmake pkg-config libasound2-dev`. **macOS** users need the Xcode command line tools and CMake. **Windows** users need the MSVC C++ build tools and CMake.

<details>
<summary><strong>Enabling desktop voice processing</strong></summary>

Add `audio-proc` and enable the desired options through [`audio_proc::set_default_config`][processing] before opening a session. They start off. If a mobile OS is already processing the microphone, keep this feature disabled.

The bundled WebRTC build needs Meson and Ninja in addition to the native toolchain. On Windows MSVC and when cross-compiling for Apple targets, put the following in the **consuming workspace root**. Cargo applies patches from that root only. See [the upstream build fix](https://github.com/tonarino/webrtc-audio-processing/pull/102).

```toml
[patch.crates-io]
webrtc-audio-processing-sys = { git = "https://github.com/5060-Solutions/webrtc-audio-processing.git", rev = "79d84c8" }
```

</details>

## Troubleshooting

Start with a [`session.stats()` snapshot][stats]. Comparing counters over a short interval helps separate network loss from a local audio problem.

| Symptom | Inspect | First check |
| --- | --- | --- |
| No incoming sound | `rx.datagrams` | If flat, check the advertised IP and port, NAT and firewall. |
| Packets arrive but fail authentication | `rx.srtp_auth_failures`, `rx.srtp_replays` | Check the negotiated profile and direction of the keys. |
| Packets arrive but never decode | `rx.other_payload_type`, `rx.last_other_payload_type`, `rx.decode_failures` | Compare the audio payload map with the peer's SDP. |
| The far end hears gaps | `tx.mic_gaps`, `tx.late_sends`, `remote` | Compare local capture and send timing with the peer's loss and jitter reports. |
| Video stalls while audio continues | `H264Receiver::stats()`, `needs_keyframe()` | Check sequence gaps, IDR cadence, SPS/PPS and negotiated feedback. |

## Development

CI covers Linux, macOS and Windows on stable and beta Rust. The G.722 tests compare against FFmpeg fixtures. G.729 tests use ITU-T Annex A and B vectors downloaded separately. The [setup script](https://github.com/5060-Solutions/rtp-engine/blob/main/setup.sh) installs build tools and enables the repository's Git hooks on supported systems.

```sh
rustup update stable
./scripts/fetch-g729-vectors.sh
cargo fmt --all -- --check
cargo clippy --locked --all-features --all-targets
G729_REQUIRE_VECTORS=1 cargo test --locked --all-features
RUSTDOCFLAGS=-Dwarnings cargo doc --locked --all-features --no-deps
```

Upgrading from 0.1? [Read the API changes](https://github.com/5060-Solutions/rtp-engine/blob/main/CHANGELOG.md), including the new sender-report timestamp argument. Stable [GitHub releases](https://github.com/5060-Solutions/rtp-engine/releases) publish to crates.io through [Trusted Publishing](https://github.com/5060-Solutions/rtp-engine/blob/main/RELEASING.md).

## License

Choose either the [MIT License](https://github.com/5060-Solutions/rtp-engine/blob/main/LICENSE-MIT) or [Apache License 2.0](https://github.com/5060-Solutions/rtp-engine/blob/main/LICENSE-APACHE).

[session]: https://docs.rs/rtp-engine/latest/rtp_engine/struct.MediaSession.html
[sockets]: https://docs.rs/rtp-engine/latest/rtp_engine/ports/struct.RtpSockets.html
[stream]: https://docs.rs/rtp-engine/latest/rtp_engine/stream/struct.MediaStream.html
[core]: https://docs.rs/rtp-engine/latest/rtp_engine/stream/struct.StreamCore.html
[video]: https://docs.rs/rtp-engine/latest/rtp_engine/rtp/video/
[srtp]: https://docs.rs/rtp-engine/latest/rtp_engine/srtp/struct.SrtpContext.html
[stats]: https://docs.rs/rtp-engine/latest/rtp_engine/rtp/struct.RtpStats.html
[processing]: https://docs.rs/rtp-engine/latest/rtp_engine/audio_proc/processor/fn.set_default_config.html
[audio-example]: https://github.com/5060-Solutions/rtp-engine/blob/main/examples/headless.rs
[video-example]: https://github.com/5060-Solutions/rtp-engine/blob/main/examples/h264.rs
[interop]: https://github.com/5060-Solutions/rtp-engine/blob/main/tests/ffmpeg_interop.rs
