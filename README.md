![5060 Solutions · rtp-engine · Real-time media for Rust. Four 20 ms Opus packets and two pictures at 25 fps share an 80 ms timeline.](https://raw.githubusercontent.com/5060-Solutions/rtp-engine/main/assets/rtp-engine.svg)

[![crates.io](https://img.shields.io/crates/v/rtp-engine?color=0284c7&label=crates.io)](https://crates.io/crates/rtp-engine) [![API documentation](https://docs.rs/rtp-engine/badge.svg)](https://docs.rs/rtp-engine/latest/rtp_engine/) [![Build and test](https://github.com/5060-Solutions/rtp-engine/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/5060-Solutions/rtp-engine/actions/workflows/ci.yml) [![Rust 1.98 or newer](https://img.shields.io/badge/rustc-1.98%2B-1e405e)](https://github.com/5060-Solutions/rtp-engine/blob/main/Cargo.toml) [![MIT or Apache 2.0](https://img.shields.io/badge/license-MIT%20or%20Apache--2.0-25796e)](#license)

**rtp-engine** carries live audio, H.264 and VP8 video over RTP. Give it a microphone and speaker, drive a server call with 20 ms PCM frames, or work directly with packets. Your application handles signaling, chooses the media route and negotiates codecs and keys.

[Quick start](#quick-start) · [Size comparison](#size-comparison) · [Performance](#performance) · [Codec benchmarks](#codec-benchmarks) · [Audio](#audio) · [Video](#video) · [Loss demo](#watch-a-stream-recover) · [Build options](#build-options) · [Troubleshooting](#troubleshooting) · [Upgrade guide](https://github.com/5060-Solutions/rtp-engine/blob/main/CHANGELOG.md)

- **Softphone** — [`MediaSession`][session] connects your microphone and speakers to the negotiated media address.
- **Voice bot or IVR** — [`MediaStream`][stream] sends and receives PCM on a Tokio UDP socket.
- **Custom transport** — [`StreamCore`][core] handles packets on your clock, with your own I/O and pacing.
- **Video endpoint** — [H.264 and VP8 packetizers and receivers][video] move encoded pictures between your encoder and decoder.

## Quick start

Run these examples from a checkout. They use synthetic media and need no account, microphone or camera.

```sh
git clone https://github.com/5060-Solutions/rtp-engine.git
cd rtp-engine

# Two local UDP endpoints with fresh SRTP keys
cargo run --locked --no-default-features --features stream --example headless

# Reorder fragments, lose one, request a keyframe and recover
cargo run --locked --no-default-features --features video --example h264

# Split a VP8 keyframe, swap the last two packets and reassemble
cargo run --locked --no-default-features --features video --example vp8
```

See the source for [encrypted audio][audio-example], [H.264 recovery][video-example] and [VP8 reassembly][vp8-example]. To try Rust Opus over SRTP, run the audio example with `--no-default-features --features stream,opus`.

### Add it to your project

```toml
[dependencies]
rtp-engine = "0.2.4"
```

The defaults include audio devices, Opus and SRTP support. For a server, use `rtp-engine = { version = "0.2", default-features = false, features = ["stream"] }`. For H.264 and VP8 transport alone, replace `"stream"` with `"video"`.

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

## Size comparison

Each program reads 160 encoded PCMU bytes and emits the same 172-byte packet. The Linux ARM64 probes separate the app’s runtime from the media library. The [native host](https://github.com/5060-Solutions/rtp-engine/blob/main/benchmarks/size/host.c) uses C startup and I/O and calls Rust for the header.

| Program | Executable | Shared libraries¹ | Total |
| --- | ---: | ---: | ---: |
| rtp-engine 0.2.2 in a native host, static compiler runtime | 66 KiB | 0 KiB | **66 KiB** |
| PJMEDIA 2.18 in a native host, either runtime setting | 66 KiB | 66 KiB | **133 KiB** |
| rtp-engine in a native host, default linking | 66 KiB | 131 KiB | **197 KiB** |
| rtp-engine in a standalone Rust CLI | 261 KiB | 131 KiB | **391 KiB** |
| GStreamer 1.26.2 | 66 KiB | 5,092 KiB | **5.04 MiB** |

¹ Totals count linked libraries once, excluding system glibc and its loader. The compiler-runtime switch is `-static-libgcc`. It leaves glibc dynamically linked. Columns round independently.

**Where do the bytes go?** The Rust CLI already totals 391 KiB with a fixed header and no RTP library. Replacing the fixed header with rtp-engine adds 284 bytes of executable text and initialized data in this build. A native host can link the Rust header writer without pulling in Rust’s command-line startup and I/O.

The standalone **media demos** total 455 KiB for H.264, 455 KiB for VP8, 776 KiB for G.722 over SRTP and 1.01 MiB for the earlier libopus build over SRTP. The video demos take encoded pictures as input. A full softphone also includes signaling, device access, UI and codecs.

Run `./scripts/measure-size.sh` with Docker. [See the controls, exact byte counts and build settings][sizes].

## Performance

![Time per operation for a 160-byte packet. Rust with buffer reuse takes 4.46 ns to build, 2.40 ns to parse and 33.78 ns for PCMU round trip. PJMEDIA takes 8.79, 4.09 and 108.56 ns.](https://raw.githubusercontent.com/5060-Solutions/rtp-engine/main/assets/performance.svg)

Results for rtp-engine 0.2.1. Median of 93 batch averages per case on one Linux ARM64 virtual CPU on an Apple M4 Max. Each pair of bars has its own scale. Lower is faster.

| Work | Rust, reused buffer | Rust, owned API | PJMEDIA 2.18, reused buffer |
| --- | ---: | ---: | ---: |
| Build RTP with 160 payload bytes | **4.46 ns** | 14.73 ns | 8.79 ns |
| Parse RTP with 160 payload bytes | **2.40 ns** | 6.37 ns | 4.09 ns |
| Build RTP with 1,200 payload bytes | **18.50 ns** | 31.02 ns | 23.25 ns |
| Parse RTP with 1,200 payload bytes | **2.38 ns** | 6.41 ns | 4.09 ns |
| PCMU encode → RTP → parse → decode | **33.78 ns** | 39.98 ns | 108.56 ns |

**For a busy media loop**, reuse one datagram buffer per sender and borrow the received payload. `RtpView` validates header extensions and padding without allocating. The owned API is convenient when a packet needs to outlive the receive buffer.

```rust
use rtp_engine::rtp::{RtpHeader, RtpView};

let mut wire = [0_u8; 1500];
let header = RtpHeader::new(0, 42, 8_000, 7);
let n = header.write_packet(&[0xff; 160], &mut wire).unwrap();
let view = RtpView::parse(&wire[..n]).unwrap();
assert_eq!(view.payload.len(), 160);
assert_eq!(view.sequence, 42);
```

The owned Rust API still takes more time than PJMEDIA on packet-only operations. One 20 ms PCMU frame took 424.81 ns on [0.2.0][previous-performance] and 39.98 ns through the same API on 0.2.1. These measurements exclude sockets, encryption, scheduling, devices and playout.

Run `./scripts/measure-performance.sh`. [Inspect the implementations, raw timings, allocation controls and p95 values][performance].

### Codec benchmarks

The [codec benchmark][codecs] compares 0.2.1 with 0.2.2 on identical inputs. Audio includes a full 20 ms frame through encoding, RTP, parsing and decoding. Video covers splitting and writing an already encoded picture. Lower is faster.

![Median time to process a frame. G.722 takes 9.60 µs and H.264 packetization takes 392 ns with reusable buffers.](https://raw.githubusercontent.com/5060-Solutions/rtp-engine/main/assets/codecs.svg)

<!-- codec-results -->
| Work | 0.2.1 | 0.2.2 with reuse | Rust allocations per frame¹ |
| --- | ---: | ---: | ---: |
| G.711 μ-law | 63.78 ns | 41.60 ns | 4 → 0 |
| G.711 A-law | 70.04 ns | 47.01 ns | 4 → 0 |
| G.722 | 14.34 µs | 9.60 µs | 9 → 0 |
| G.729 | 51.32 µs | 49.44 µs | 5 → 0 |
| G.729 with DTX | 25.48 µs | 23.66 µs | 2.195 → 0 |
| Opus | 154.82 µs | 153.46 µs | 5 → 0 |
| H.264 | 3.19 µs | 391.90 ns | 6.781 → 0 |
| VP8 | 261.49 ns | 214.73 ns | 5.781 → 0 |
<!-- /codec-results -->

¹ Median time across 93 batches per case on one Linux ARM64 virtual CPU. Allocations count Rust allocation and reallocation calls after warm-up. G.729 DTX includes silent frames. [See the owned API, SRTP, p95, raw samples and CPU settings][codecs].

**These earlier Opus timings used libopus.** See [Rust Opus measurements](benchmarks/opus/README.md) for the current backend. The reusable path avoided five Rust allocations per frame in this test. Use `StreamCore::set_opus_complexity` to trade encoder effort for CPU time. The range is 0 through 10. Lower settings can change the sound. The Rust encoder starts at complexity 10.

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

Since **0.2.4**, microphone packets, keepalives and telephone events share one ordered sender. When capture starts, real audio takes over from startup silence. Muting still sends periodic keepalives. On Linux the engine requests a 10 ms input period on supported devices to reduce bursts. A rejected period falls back to the device default.

For custom signal processing, attach one `audio_proc::PcmFilter` to each direction with `set_capture_filter` and `set_render_filter`. Both default to off. Capture runs after echo control, render after decoding. Prepare and swap filters on a control thread. Keep the audio callback nonblocking and discard buffered speech on `reset`.

### Running without devices

A [`MediaStream`][stream] runs on your task. Pace `send_frame` every 20 ms and handle `recv_frame` events for audio, DTMF and timeouts. Each audio frame tells you whether it was received, concealed or generated as silence. The default jitter buffer starts at 40 ms and adapts between 20 and 120 ms.

Prefer your own event loop? [`StreamCore`][core] accepts datagrams through `ingest`, returns events from `playout` and hands you outgoing datagrams from `packetize`. You supply the time and the sockets.

For a long-running stream, keep one `stream::DatagramBatch` per sender. Send only the slice returned by `packetize_into`. It can be empty during silence or hold several datagrams at the end of a digit. Call `ingest_in_place` with a mutable socket buffer to decrypt there. The jitter buffer keeps its own payload.

### Protecting the call

The `srtp` feature provides SRTP and SRTCP with AES-CM-128 and HMAC-SHA1-80. **Enabling the feature alone leaves plain RTP sessions unencrypted.** Supply separate inbound and outbound [contexts][srtp] through `SrtpPair` or `MediaSession::start_on_sockets_with_srtp_keys_and_devices`. Exchange keys over authenticated, confidential signaling. Keep keys and SDP crypto attributes out of logs.

Starting in **0.2.3**, a sender can discard the rest of a packetized picture even when the sequence numbers cross zero. The next keyframe uses the correct rollover counter. Each context tracks up to 64 outbound SSRCs independently. Use a fresh SSRC when restarting a sequence with the same key and keep gaps below 32,768 packets. For a retransmission, retain the original encrypted datagram.

## Video

Enable `video` for both payload formats. The application handles camera access, compression, playback, congestion control and pacing. Each sender takes one complete encoded picture and a 90 kHz timestamp. Set the payload budget after reserving space for network, RTP and security headers.

| Format | Send | Receive |
| --- | --- | --- |
| [H.264][rfc-h264] · `packetization-mode=1` | `H264Packetizer` takes NAL units or Annex B and sends single NAL or FU-A. | `H264Receiver` accepts single NAL, STAP-A and FU-A and emits Annex B. Supply SPS/PPS to the decoder in-band or during negotiation. |
| [VP8][rfc-vp8] | `Vp8Packetizer` takes a raw picture without IVF headers and adds a 15-bit PictureID. | `Vp8Receiver` handles short, long and absent PictureIDs and emits raw VP8 for the decoder. |

1. **Receive.** Use one receiver per SSRC. Feed `push_rtp` authenticated, decrypted RTP. Supply elapsed time from one monotonic clock to both `push_rtp` and `poll`.
2. **Recover.** In-order packets proceed immediately. With regular polling a gap waits up to 32 packets or 30 ms. After damage the receiver waits for an H.264 IDR or VP8 keyframe. When negotiated, `take_pli` returns a rate-limited [Picture Loss Indication](https://www.rfc-editor.org/rfc/rfc4585#section-6.3.1) to send over RTCP.
3. **Synchronize.** Derive timestamps from capture time with `video_timestamp`. Use `SenderClock` to map audio and video to NTP time from RTCP sender reports when the tracks share a clock and CNAME.

For repeated sends, keep one `rtp::video::VideoBatch` and use `packetize_annex_b_into` for Annex B or `packetize_into` for NAL units and VP8. Serialize the borrowed packets with `RtpPacket::write_to`. Consume the returned slice before using the batch again.

Both formats limit a picture to 2 MiB and 4,096 packets. H.264 counts Annex B start codes and allows up to 1,024 NAL units. See the [video API][video] for timing and feedback details.

## Watch a stream recover

![At 24 fps, loss at frame 10 interrupts video for 14 frames. The next keyframe at frame 24 restores the picture while Opus continues.](https://raw.githubusercontent.com/5060-Solutions/rtp-engine/main/assets/recovery.svg)

The [interop test][interop] runs a five-second 640 × 360 test pattern and a 440 Hz tone over separate loopback UDP sockets. FFmpeg supplies separate H.264 and VP8 reference runs, each with concurrent Opus. One receiver gets every packet. A second loses one video fragment. A third receives repacketized pictures with adjacent packets swapped.

| Measured for each format | Result |
| --- | --- |
| Normal video | All 120 decoded frame hashes matched the reference. |
| Simulated loss | The fragment was lost at frame 10. All 106 retained frames matched, including the next keyframe at frame 24. |
| Concurrent Opus | All 251 payloads matched byte for byte, including the final padded packet. |

The missing 14 pictures span 583 ms at 24 fps. The test observes the keyframe request locally and waits for the scheduled keyframe. A live encoder can respond earlier. End-to-end call latency depends on capture, network and playback conditions.

Run it with `ffmpeg` and `ffprobe` on your path and the libx264, libvpx and libopus encoders available. On macOS, set `RTP_TEST_VIDEOTOOLBOX=1` to use hardware H.264 encoding instead.

```sh
cargo test --locked --no-default-features --features video \
  --test ffmpeg_interop -- --ignored --nocapture
```

## Build options

The repository follows current **stable Rust** and tests the minimum compiler, **Rust 1.98**, separately. The crate uses the 2024 edition.

| Cargo feature | Default | What it enables | Build requirements |
| --- | :---: | --- | --- |
| Core | Always | RTP, RTCP, G.711, G.722, G.729, resampling, jitter buffering and STUN helpers | Rust |
| `g711` | Yes | Compatibility flag. G.711 remains available with defaults disabled. | Rust |
| `opus` | Yes | Rust Opus via `kodecs-opus`, including SILK, hybrid and CELT | Rust |
| `opus-libopus` | No | Reference libopus built through `opusic-c` | CMake and a C compiler |
| `srtp` | Yes | SRTP and SRTCP contexts | Rust |
| `device` | Yes | CPAL input and output, audio taps | Platform audio libraries |
| `stream` | No | Headless streams and packet processing, includes `srtp` | Rust |
| `video` | No | H.264 and VP8 RTP, RTCP feedback and sender timing | Rust |
| `sonora-aec` | No | Experimental desktop echo cancellation, noise suppression and gain control | Rust |
| `audio-proc` | No | Desktop echo cancellation, noise suppression and gain control | C++ toolchain, Meson and Ninja |

### Opus backends

```sh
cargo run --locked --no-default-features --features stream,opus --example headless
```

The default `opus` feature uses Rust for `OpusEncoder`, `OpusDecoder` and the stream factories. No C toolchain is needed for this codec. Enable `opus-libopus` to use the reference library instead. Cargo unifies features across dependencies, so an explicit `opus-libopus` request takes precedence when both are enabled. In that case the Rust types remain accessible as `codec::RustOpusEncoder` and `codec::RustOpusDecoder`.

Both backends target 32 kbps mono by default. Use `with_bitrate(bps)` for a different target or `RustOpusEncoder::wideband_speech()` for a 16 kbps wideband speech profile. SILK runs inside standard Opus with the same 48 kHz RTP clock. The speech profile produced SILK at 10–60 ms in our tests. Frames shorter than 10 ms use CELT. In-band recovery depends on the encoder's bit budget and speech activity.

See the [size, speed and recovery measurements](benchmarks/opus/README.md) before choosing a backend.

**Linux** users building the defaults on Debian or Ubuntu can install `build-essential pkg-config libasound2-dev`. **macOS** users need the Xcode command line tools. **Windows** users need the MSVC C++ build tools.

<details>
<summary><strong>Enabling desktop voice processing</strong></summary>

Add `audio-proc` and enable the desired options through [`audio_proc::set_default_config`][processing] before opening a session. They start off. If a mobile OS is already processing the microphone, keep this feature disabled.

For desktop testing without the WebRTC C++ build, enable `sonora-aec` alone. The same configuration API drives Sonora. If both features are enabled, `audio-proc` takes precedence. Keep both off on mobile. Validate speakerphone echo, double talk and Bluetooth route changes on hardware before deploying Sonora.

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
| Video stalls while audio continues | `stats()` and `needs_keyframe()` on the video receiver | Check sequence gaps, keyframe cadence, negotiated feedback and H.264 SPS/PPS. |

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
[vp8-example]: https://github.com/5060-Solutions/rtp-engine/blob/main/examples/vp8.rs
[rfc-h264]: https://www.rfc-editor.org/rfc/rfc6184
[rfc-vp8]: https://www.rfc-editor.org/rfc/rfc7741
[previous-performance]: https://github.com/5060-Solutions/rtp-engine/blob/927cc53/benchmarks/throughput/README.md
[performance]: https://github.com/5060-Solutions/rtp-engine/tree/main/benchmarks/throughput
[codecs]: https://github.com/5060-Solutions/rtp-engine/tree/main/benchmarks/codecs
[sizes]: https://github.com/5060-Solutions/rtp-engine/tree/main/benchmarks/size
[interop]: https://github.com/5060-Solutions/rtp-engine/blob/main/tests/ffmpeg_interop.rs
