# Changelog

## Unreleased

- Reuse received payload buffers and add StreamCore::playout_into for caller-owned PCM.

- Reuse buffers for desktop capture, playout and streaming sample-rate conversion. Use `StreamResampler::process_into` to reuse output across calls.
- Raise the minimum Rust version to 1.98. Switch the default `opus` feature to `kodecs-opus` 0.3.2 (pinned fork) with in-band FEC, a wideband speech profile and cross-decoding tests. Enable `opus-libopus` to retain the C reference library.
- Feed complete speaker frames directly to the echo canceller. Only partial frames need buffering.
- Add `OpusEncoder::with_bitrate` for setting the target speech bitrate.

## 0.2.4

- Send microphone audio, keepalives and telephone events in sequence from one `MediaSession` writer. A bounded queue accepts bursts without blocking capture or waiting for the next frame.
- Stop sending startup silence as soon as microphone packets take over. Muted keepalives continue on their usual schedule.
- On Linux, request 10 ms microphone callbacks when the device supports them. Fall back to the device default if the driver rejects the request. RTP frames keep their negotiated duration.

## 0.2.3

- Keep SRTP audio and video working across a sequence wrap when a sender discards part of a packet batch. Late fragments from the previous cycle use their original counter.
- Track up to 64 outbound SSRCs independently. The first source stays inline. Additional sources share no rollover state, and exceeding the limit returns an error.
- Exercise canceled H.264 and VP8 pictures followed by fresh encrypted keyframes. The public API and codec defaults are unchanged.

## 0.2.2

- Reuse audio packet and datagram storage with `AudioEncoder::encode_packets_into` and `StreamCore::packetize_into`. `MediaStream` now uses reusable sends and `ingest_in_place` for authenticated receive. Existing owned APIs remain available.
- Compact the G.722 filter history and replace iterative G.729 fixed-point operations. Keep the G.722 FFmpeg results and G.729 Annex A/B reference vectors bit-exact.
- Borrow Opus samples without copying and decode into the caller's buffer. `set_opus_complexity` on the encoder or `StreamCore` makes the CPU and sound quality tradeoff opt-in.
- Split H.264 Annex B with a faster start-code scan and reuse payload storage for both H.264 and VP8 with `VideoBatch`.
- Add optional per-direction `PcmFilter` hooks to device sessions, with a reset on capture discontinuity and control-thread teardown.
- Add reproducible [codec measurements](benchmarks/codecs) for plain RTP, SRTP and video, refresh the [size comparison](benchmarks/size) and fix the performance links in the README.

## 0.2.1

- Encode and decode G.711 μ-law and A-law without a per-sample segment search. Tests compare every possible input with 0.2.0.
- Build a packet with one allocation or write it directly into caller-owned storage with `RtpHeader::write_packet` and `RtpPacket::write_to`.
- Parse a borrowed `RtpView` including CSRCs and header extensions. The view validates and removes padding. The original `parse_rtp` API retains its padding behavior.
- Expose the reserved control socket through `RtpSockets::rtcp` for video feedback. Binding port zero now reserves a real adjacent pair.
- Added in-place SRTP protection and authenticated decryption. The receive path checks the tag and replay window before modifying the packet.
- Device audio now parses each datagram once and validates it before learning a symmetric RTP destination. Video and headless audio use borrowed parsing.
- Extended the [throughput](benchmarks/throughput) and [binary size](benchmarks/size) comparisons with PJMEDIA.

## 0.2.0

### Upgrading from 0.1.0

- The minimum Rust version is now 1.89. The crate uses the 2024 edition.
- Pass the stream’s current RTP timestamp as the fourth argument to `rtp::build_rtcp_sr`. Use the media clock that belongs to that stream. A sender report for a 48 kHz Opus stream must use its 48 kHz timeline.
- The codec set has grown. Review exhaustive matches on `CodecType` and specify which codecs your application negotiates.
- The `opus` feature now builds libopus through `opusic-c`. Install CMake and a native C build toolchain. Existing default features remain enabled.

### H.264 and VP8 transport

- The opt-in `video` feature adds packetization and bounded reassembly for H.264 in non-interleaved mode. It accepts single NAL, FU-A and STAP-A and returns Annex B pictures. Applications provide the encoder, decoder, sockets and camera.
- VP8 supports raw encoded pictures, partition signaling, fragmented RTP and both lengths of PictureID. The sender uses 15-bit IDs and the receiver also accepts streams without them.
- Added gap handling, refresh requests through RTCP PLI, a 90 kHz capture clock and sender-report timing for synchronizing tracks.
- Added device-free audio and video demos and a reproducible FFmpeg loopback test with intentional video loss and concurrent Opus.

### Media and diagnostics

- Added G.722 and G.729 Annex A with Annex B voice activity detection, discontinuous transmission and comfort noise.
- Added the optional headless `stream` API, sessions on already-bound sockets, audio taps, tones and per-session voice processing controls.
- Added receive quality, send timing, remote RTCP reports and SRTP authentication counters. Recording now places the two legs on one media timeline.
- Encrypted sessions now drop media, DTMF and RTCP packets if protection fails or the key context becomes unavailable.
- Fixed key material appearing in debug output and retained SRTP replay protection across source changes.
- Restored builds without default features, including standalone codecs, headless streaming and video without CPAL or SRTP.

### Size comparison

The [size benchmark](benchmarks/size) verifies identical RTP output from PJMEDIA, rtp-engine and GStreamer. It also measures the standalone secure audio and video transport examples.

### Releases

Development and release builds follow current stable Rust. CI checks Rust 1.89 separately. Stable GitHub releases publish the matching package to crates.io through [Trusted Publishing](RELEASING.md).

## 0.1.0

Initial crates.io release on March 6, 2026.
