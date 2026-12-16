# Changelog

## 0.2.0

### Upgrading from 0.1.0

- The minimum Rust version is now 1.89. The crate uses the 2024 edition.
- Pass the stream’s current RTP timestamp as the fourth argument to `rtp::build_rtcp_sr`. Use the media clock that belongs to that stream. A sender report for a 48 kHz Opus stream must use its 48 kHz timeline.
- The codec set has grown. Review exhaustive matches on `CodecType` and specify which codecs your application negotiates.
- The `opus` feature now builds libopus through `opusic-c`. Install CMake and a native C build toolchain. Existing default features remain enabled.

### Media and diagnostics

- Added G.722 and G.729 Annex A with Annex B voice activity detection, discontinuous transmission and comfort noise.
- Added the optional headless `stream` API, sessions on already-bound sockets, audio taps, tones and per-session voice processing controls.
- Added receive quality, send timing, remote RTCP reports and SRTP authentication counters. Recording now places the two legs on one media timeline.
- Fixed key material appearing in debug output and retained SRTP replay protection across source changes.

### Releases

Stable GitHub releases publish the matching package to crates.io through [Trusted Publishing](RELEASING.md).

## 0.1.0

Initial crates.io release on March 6, 2026.
