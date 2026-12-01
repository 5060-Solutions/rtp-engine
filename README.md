<p align="center">
  <img src="assets/logo.svg" alt="rtp-engine logo" width="200">
</p>

<h1 align="center">rtp-engine</h1>

<p align="center">
A pure Rust RTP media engine for VoIP applications.<br>
Similar in scope to PJMEDIA, but designed from the ground up for Rust with modern async support.
</p>

<p align="center">
  <a href="https://crates.io/crates/rtp-engine"><img src="https://img.shields.io/crates/v/rtp-engine.svg" alt="Crates.io"></a>
  <a href="https://docs.rs/rtp-engine"><img src="https://docs.rs/rtp-engine/badge.svg" alt="Documentation"></a>
  <img src="https://img.shields.io/badge/rust-1.85%2B-orange.svg" alt="Rust 1.85+">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg" alt="License"></a>
  <a href="https://github.com/5060-Solutions/rtp-engine/actions"><img src="https://github.com/5060-Solutions/rtp-engine/workflows/CI/badge.svg" alt="Build Status"></a>
</p>

## Features

- **Audio Codecs**: G.711 μ-law (PCMU), G.711 A-law (PCMA), G.722, G.729 Annex A with Annex B VAD/DTX/comfort noise (pure Rust, bit-exact against the ITU-T test vectors), and Opus
- **RTP/RTCP**: Complete packet construction, parsing, and statistics per RFC 3550
- **SRTP/SRTCP**: AES-CM-128-HMAC-SHA1-80 encryption per RFC 3711
- **Jitter Buffer**: Adaptive and fixed modes with packet reordering and loss concealment
- **Audio Devices**: Cross-platform capture and playback via cpal
- **Echo Cancellation**: Optional AEC and noise suppression via WebRTC's audio processing module
- **Resampling**: Automatic sample rate conversion between codecs and devices
- **Symmetric RTP**: Comedia-style NAT traversal with learned endpoints
- **Headless streams** (`stream` feature): a per-call `MediaStream` with PCM frames in and out, no audio device and no threads, for servers
- **DTMF**: RFC 2833 telephone-event transmission
- **Sequence Rollover**: Proper 16-bit sequence number rollover handling for long calls (22+ minutes)

## Installation

Add to your `Cargo.toml`:

```toml
[dependencies]
rtp-engine = "0.1"
```

Or with specific features:

```toml
[dependencies]
rtp-engine = { version = "0.1", default-features = false, features = ["g711", "srtp"] }
```

## Quick Start

### Basic Media Session

```rust
use rtp_engine::{MediaSession, CodecType, ToneSpec};
use std::net::SocketAddr;
use std::time::Duration;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let remote: SocketAddr = "192.168.1.100:5004".parse()?;
    
    // Start a media session with G.711 μ-law
    let session = MediaSession::start(10000, remote, CodecType::Pcmu).await?;
    
    // The session automatically:
    // - Captures audio from the default microphone
    // - Encodes with the specified codec
    // - Sends RTP packets to the remote endpoint
    // - Receives and decodes incoming RTP
    // - Plays audio to the default speaker
    
    // Send DTMF digit
    session.send_dtmf("1");
    
    // Mute/unmute microphone
    session.set_mute(true);
    session.set_mute(false);

    // Play a short tone into the call, heard by both parties (for example a
    // recording consent beep); `stop_tone()` ends a repeating one. A call
    // recording contains the tone on both channels (see "Tones" below).
    session.play_tone(ToneSpec::new(1400.0, Duration::from_millis(200), -15.0))?;
    
    // Get real-time statistics
    let stats = session.stats();
    println!("Packets sent: {}", stats.packets_sent);
    println!("Packets received: {}", stats.packets_received);
    println!("Packets lost: {}", stats.packets_lost);
    println!("Jitter: {:.2}ms", stats.jitter_ms);
    
    // Stop the session
    session.stop();
    Ok(())
}
```

### With SRTP Encryption

```rust
use rtp_engine::{MediaSession, CodecType, SrtpContext};
use std::net::SocketAddr;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let remote: SocketAddr = "192.168.1.100:5004".parse()?;
    
    // Generate keying material for SDP offer
    let (srtp_ctx, key_material) = SrtpContext::generate()?;
    
    // Include in your SDP:
    // a=crypto:1 AES_CM_128_HMAC_SHA1_80 inline:{key_material}
    
    // Start encrypted session
    let session = MediaSession::start_with_srtp(
        10000,
        remote,
        CodecType::Pcmu,
        srtp_ctx,
    ).await?;
    
    // ... use session as normal
    
    session.stop();
    Ok(())
}
```

### Using Codecs Directly

```rust
use rtp_engine::codec::{CodecType, create_encoder, create_decoder};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Create encoder and decoder
    let mut encoder = create_encoder(CodecType::Pcmu)?;
    let mut decoder = create_decoder(CodecType::Pcmu)?;
    
    // Encode 20ms of audio (160 samples at 8kHz)
    let pcm: Vec<i16> = vec![0; 160]; // Your audio samples
    let mut encoded = Vec::new();
    let samples_consumed = encoder.encode(&pcm, &mut encoded);
    
    // encoded now contains 160 bytes of G.711 data
    
    // Decode back to PCM
    let mut decoded = Vec::new();
    decoder.decode(&encoded, &mut decoded);
    
    // decoded now contains 160 i16 samples
    Ok(())
}
```

### Using the Jitter Buffer

```rust
use rtp_engine::{JitterBuffer, JitterConfig, JitterMode};

fn main() {
    // Create an adaptive jitter buffer
    let config = JitterConfig {
        mode: JitterMode::Adaptive {
            min_delay_ms: 20,
            max_delay_ms: 200,
            target_delay_ms: 60,
        },
        max_packets: 50,
        clock_rate: 8000,
    };
    
    let mut jitter_buf = JitterBuffer::new(config);
    
    // Push incoming RTP packets (can arrive out of order)
    jitter_buf.push(sequence_num, timestamp, payload.clone());
    
    // Pop packets in correct order for playout
    while let Some(packet) = jitter_buf.pop() {
        match packet {
            Some(data) => play_audio(&data),
            None => play_concealment_frame(), // Packet was lost
        }
    }
    
    // Get statistics
    let stats = jitter_buf.stats();
    println!("Packets received: {}", stats.packets_received);
    println!("Packets reordered: {}", stats.packets_reordered);
    println!("Packets lost: {}", stats.packets_lost);
}
```

### Building RTP Packets Manually

```rust
use rtp_engine::rtp::{RtpHeader, RtpPacket};

fn main() {
    // Create an RTP header
    let header = RtpHeader::new(
        0,          // payload type (PCMU)
        1234,       // sequence number
        160000,     // timestamp
        0xDEADBEEF, // SSRC
    ).with_marker(); // Set marker bit
    
    // Create a complete packet
    let packet = RtpPacket::new(header, payload_data);
    
    // Serialize to bytes
    let bytes = packet.to_bytes();
    
    // Parse received bytes
    if let Some(parsed) = RtpPacket::parse(&received_bytes) {
        println!("Seq: {}, TS: {}", parsed.header.sequence, parsed.header.timestamp);
    }
}
```

### SRTP Protection/Unprotection

```rust
use rtp_engine::SrtpContext;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Create from base64 keying material (from SDP)
    let mut ctx = SrtpContext::from_base64("YWJjZGVmZ2hpamtsbW5vcHFyc3R1dnd4eXoxMjM0NTY=")?;
    
    // Protect (encrypt + authenticate) RTP
    let rtp_packet = build_rtp_packet();
    let srtp_packet = ctx.protect_rtp(&rtp_packet)?;
    
    // Unprotect (verify + decrypt) SRTP
    let decrypted = ctx.unprotect_rtp(&received_srtp)?;
    
    // Same for RTCP
    let srtcp = ctx.protect_rtcp(&rtcp_packet)?;
    let rtcp = ctx.unprotect_rtcp(&received_srtcp)?;
    
    Ok(())
}
```

### Tones

`MediaSession::play_tone` puts a short tone into a live call, for example a
recording consent beep. It is mixed into the outgoing audio after microphone
processing (also while the microphone is muted) and into the local playback,
so both parties hear it. A tone with no repeat interval plays once;
`ToneSpec::repeating` plays it every interval until `stop_tone()`.

- The outgoing stream and the local playback each keep their own position in
  the tone, so each hears all of it. The local tone is paced by the 20 ms
  playout timer, not by incoming packets, and plays through hold, one-way
  audio and silence suppression.
- The audio threads never wait on a lock or allocate for the tone. A session
  that plays no tone pays one atomic load per frame.
- A tone that is stopped or replaced fades out over 5 ms instead of cutting
  mid-waveform.
- **Recordings contain the tone on both channels.** The recorder is fed the
  same frames that are sent and played, so the consent tone is in the
  recording as evidence of when it sounded. While the microphone is muted the
  tone reaches the far end in the keepalive frames, and those frames are
  recorded on the TX channel too, so the muted tone is in the recording as
  well. (Unlike the microphone, muted silence is not recorded, so the TX
  channel holds only those tone frames for the muted stretch.)

## Feature Flags

| Feature | Default | Description |
|---------|---------|-------------|
| `g711` | ✓ | G.711 μ-law (PCMU) and A-law (PCMA) codecs |
| `opus` | ✓ | Opus codec at native 48 kHz with in-band FEC (requires libopus) |
| `srtp` | ✓ | SRTP/SRTCP encryption (AES-CM-128-HMAC-SHA1-80) |
| `device` | ✓ | Audio device capture and playback via cpal |
| `audio-proc` | | Acoustic echo cancellation and noise suppression (see below) |

### Echo Cancellation and Noise Suppression

```rust
use rtp_engine::audio_proc::{self, VoiceProcessorConfig};

audio_proc::set_default_config(VoiceProcessorConfig::desktop_default());
```

Sessions started afterwards pick it up.
`MediaSession::voice_processing_active()` reports whether it actually started —
it can be false with everything configured, usually because the capture and
playback devices run at different sample rates. Show that rather than assume.

Off by default: it builds WebRTC's audio processing module from C++ source, so
it needs `meson` and `ninja`. Mobile should leave it off — Android and iOS
already apply the platform's own canceller, and stacking a second on a tuned
one sounds worse than either.

Windows needs a Visual Studio developer prompt (otherwise meson finds mingw's
`g++`, which abseil will not compile against) and a patched
`webrtc-audio-processing-sys` — upstream 2.1.0 passes GCC flag syntax to MSVC.
See [5060-Solutions/webrtc-audio-processing](https://github.com/5060-Solutions/webrtc-audio-processing/tree/msvc-support).

### Minimal Build

For embedded or server-side use without audio devices:

```toml
[dependencies]
rtp-engine = { version = "0.1", default-features = false, features = ["g711"] }
```

## Architecture

```mermaid
flowchart TB
    subgraph MediaSession
        direction TB
        
        subgraph TX["Transmit Path"]
            direction LR
            Capture["🎤 Audio Capture<br/>(cpal)"]
            Enc["Encoder<br/>(G.711/Opus)"]
            RTPBuild["RTP Builder"]
            Capture --> Enc --> RTPBuild
        end
        
        subgraph RX["Receive Path"]
            direction RL
            Play["🔊 Audio Playback<br/>(cpal)"]
            Dec["Decoder<br/>(G.711/Opus)"]
            RTPParse["RTP Parser"]
            Jitter["Jitter Buffer<br/>(adaptive)"]
            RTPParse --> Jitter --> Dec --> Play
        end
        
        subgraph Stats["RTP Statistics"]
            S1["📊 Packets sent/received"]
            S2["📈 Jitter calculation"]
            S3["🔢 Sequence rollover"]
            S4["📉 Packet loss detection"]
        end
        
        RTPBuild -->|"SRTP"| Net((("🌐 Network")))
        Net -->|"SRTP"| RTPParse
    end
    
    style MediaSession fill:#1a1a2e,stroke:#16213e,color:#eee
    style TX fill:#0f3460,stroke:#16213e,color:#eee
    style RX fill:#0f3460,stroke:#16213e,color:#eee
    style Stats fill:#533483,stroke:#16213e,color:#eee
    style Net fill:#e94560,stroke:#fff,color:#fff
```

### Data Flow

```mermaid
sequenceDiagram
    participant Mic as 🎤 Microphone
    participant Enc as Encoder
    participant SRTP as SRTP
    participant Net as 🌐 Network
    participant Jitter as Jitter Buffer
    participant Dec as Decoder
    participant Spk as 🔊 Speaker

    Note over Mic,Spk: Outbound Audio
    Mic->>Enc: PCM samples (device rate)
    Enc->>Enc: Resample to the codec's rate (8kHz G.711/G.729, 48kHz Opus)
    Enc->>SRTP: Codec payload
    SRTP->>Net: Encrypted RTP

    Note over Mic,Spk: Inbound Audio  
    Net->>SRTP: Encrypted RTP
    SRTP->>Jitter: Decrypted RTP
    Jitter->>Jitter: Reorder & buffer
    Jitter->>Dec: Ordered packets
    Dec->>Spk: PCM samples
```

## Module Overview

| Module | Description |
|--------|-------------|
| `codec` | Audio encoder/decoder traits and implementations (G.711, G.722, G.729A, Opus) |
| `rtp` | RTP/RTCP packet construction, parsing, and statistics |
| `srtp` | SRTP encryption/decryption and SDP crypto attribute handling |
| `jitter` | Adaptive and fixed jitter buffer with loss concealment |
| `device` | Cross-platform audio capture and playback |
| `resample` | Sample rate conversion utilities |
| `session` | High-level `MediaSession` that orchestrates everything |
| `audio_proc` | Echo cancellation and noise suppression (opt-in) |

## Supported Platforms

| Platform | Audio Backend | Status |
|----------|---------------|--------|
| macOS | CoreAudio | ✓ Tested |
| Linux | ALSA / PulseAudio | ✓ Tested |
| Windows | WASAPI | ✓ Tested |
| iOS | CoreAudio | Should work (untested) |
| Android | AAudio / OpenSL ES | Should work (untested) |

## Performance

- **Codec latency**: < 1ms for G.711, ~2.5ms for Opus
- **Jitter buffer**: Configurable 20-200ms adaptive delay
- **Memory**: ~50KB per active session (excluding audio buffers)
- **CPU**: Minimal overhead; Opus uses optimized libopus

## Testing

The crate includes comprehensive tests:

```bash
# Run all tests
cargo test

# Run with all features
cargo test --all-features

# Run specific module tests
cargo test jitter
cargo test srtp
cargo test codec
```

The G.729 tests check the codec bit for bit against the ITU-T G.729 Annex A
and Annex B test vectors. Those are ITU-T material and are not in this repository; fetch
them once with `./scripts/fetch-g729-vectors.sh` (into `target/g729-vectors`,
or wherever `G729_TEST_VECTORS` points). Without them the G.729 vector tests
print a notice and skip, unless `G729_REQUIRE_VECTORS` is set, as CI sets it.

G.729 here is Annex A with Annex B. Receiving needs nothing set: SID frames
and DTX pauses play as comfort noise. Sending DTX is off by default, so the
encoder's output suits any peer; set `StreamConfig::dtx`, call
`MediaSession::set_dtx(true)`, or use `codec::create_encoder_with_dtx` only
when the peer negotiated `annexb=yes`,
which is the SDP default when the `annexb` parameter is absent.

**Test coverage**: 137 unit tests + 4 doc tests covering:
- Codec roundtrip accuracy
- RTP sequence number rollover (RFC 3550)
- SRTP encryption/decryption and ROC handling
- Jitter buffer reordering and loss detection
- All edge cases and error conditions

## RFC Compliance

| RFC | Description | Status |
|-----|-------------|--------|
| RFC 3550 | RTP: Real-Time Transport Protocol | ✓ Implemented |
| RFC 3551 | RTP Profile for Audio/Video | ✓ Implemented |
| RFC 3711 | SRTP: Secure Real-time Transport | ✓ Implemented |
| RFC 2833 | RTP Payload for DTMF Digits | ✓ Implemented |
| RFC 3261 | SIP (crypto attribute parsing) | Partial |

## Comparison with Alternatives

| Feature | rtp-engine | PJMEDIA | GStreamer |
|---------|------------|---------|-----------|
| Language | Pure Rust | C | C |
| Async | Native tokio | Thread-based | Thread-based |
| Memory safety | Guaranteed | Manual | Manual |
| Binary size | ~500KB | ~2MB | ~10MB+ |
| G.711 | ✓ | ✓ | ✓ |
| Opus | ✓ | ✓ | ✓ |
| SRTP | ✓ | ✓ | ✓ |
| Jitter buffer | Adaptive | Adaptive | Adaptive |

## License

Licensed under either of:

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or http://www.apache.org/licenses/LICENSE-2.0)
- MIT license ([LICENSE-MIT](LICENSE-MIT) or http://opensource.org/licenses/MIT)

at your option.

## Development Setup

After cloning the repository, run the setup script to install dependencies, configure git hooks, and verify everything builds:

```bash
./setup.sh
```

This will:
- Install/update the Rust toolchain with `rustfmt` and `clippy`
- Install system dependencies (ALSA + Opus on Linux, Opus on macOS)
- Configure pre-commit hooks that run `cargo fmt --check` and `cargo clippy`
- Build the project and run all checks

## Contributing

Contributions are welcome! Please:

1. Fork the repository
2. Run `./setup.sh` to set up your development environment
3. Create a feature branch (`git checkout -b feature/amazing-feature`)
4. Ensure tests pass (`cargo test`)
5. Ensure clippy passes (`cargo clippy`)
6. Commit your changes — the pre-commit hook will catch formatting and lint issues
7. Push to the branch (`git push origin feature/amazing-feature`)
8. Open a Pull Request

## Acknowledgments

- [cpal](https://github.com/RustAudio/cpal) - Cross-platform audio I/O
- [audiopus](https://github.com/nickelc/audiopus) - Rust bindings for libopus

---

Made with ❤️ by [5060 Solutions](https://5060solutions.com)
