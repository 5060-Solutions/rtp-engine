# RTP size comparison

To measure the cost of constructing an RTP packet, these three programs build **the same packet**. To show what a working piece of a call costs, a second test builds and runs four rtp-engine examples.

From the repository root, run the [measurement script](../../scripts/measure-size.sh) on a machine with Docker and a Linux container runtime.

```sh
./scripts/measure-size.sh
```

The first build downloads dependencies and compiles PJPROJECT. The final run uses only loopback networking. The report prints compiler and library versions, checks every output byte, runs all four examples and lists linked libraries for each executable. The script uses the host architecture by default. To repeat the ARM64 build on a different host, use `DOCKER_DEFAULT_PLATFORM=linux/arm64` with Docker's ARM64 emulation enabled.

## One packet

Each probe reads 160 already encoded PCMU bytes from stdin and writes the serialized packet to stdout. [measure.py](measure.py) supplies the byte sequence 0 through 159 and checks it against the original data prefixed with `80 00 00 2a 00 00 1f 40 00 00 00 07`. That is RTP version 2, payload type 0, sequence 42, timestamp 8,000 and SSRC 7. No codecs, audio devices, SIP stack, network or encryption are necessary for this task.

| Probe and source | Stripped executable | Linked libraries | Total bytes |
| --- | ---: | ---: | ---: |
| [PJMEDIA 2.18](pjmedia.c) | 67,992 | 67,736 | 135,728 |
| [rtp-engine 0.2.0](packet.rs) | 267,032 | 133,768 | 400,800 |
| [GStreamer 1.26.2](gstreamer.c) | 67,648 | 5,213,928 | 5,281,576 |

## Working examples

The examples below do different work. These totals describe standalone executables, so adding them would count shared code more than once. All use `--no-default-features`.

| Source | Features | Stripped executable | Linked libraries | Total bytes |
| --- | --- | ---: | ---: | ---: |
| [H.264 recovery](../../examples/h264.rs) | `video` | 332,512 | 133,768 | 466,280 |
| [VP8 keyframe](../../examples/vp8.rs) | `video` | 332,608 | 133,768 | 466,376 |
| [G.722 over SRTP](../../examples/headless.rs) | `stream` | 660,440 | 133,768 | 794,208 |
| [Opus over SRTP](../../examples/headless.rs) | `stream,opus` | 922,584 | 133,768 | 1,056,352 |

The audio examples encode and decode synthetic audio over encrypted loopback UDP. The video examples packetize and reassemble encoded input in memory. They include no encoder, decoder, display or camera library. The separate [FFmpeg test](../../tests/ffmpeg_interop.rs) verifies decoded video and concurrent Opus.

## Build and accounting

- Measured on Linux ARM64 with Debian trixie, Rust 1.100.1 and GCC 14.2.0. The [Dockerfile](Dockerfile) pins the base image by digest and [PJPROJECT 2.18](https://github.com/pjsip/pjproject/releases/tag/2.18) by SHA-256. Rust uses the repository lockfile. Debian packages can change with distribution updates.
- Rust uses size optimization (`s`), fat LTO, one codegen unit, panic abort and stripped symbols. C uses `-Os`, function and data sections and linker garbage collection. The build strips all probes with the same `strip --strip-all` command.
- PJMEDIA links from static archives with sound, video and TLS disabled. The Rust probe links rtp-engine statically with default features disabled. [GstRTPBuffer](https://gstreamer.freedesktop.org/documentation/rtplib/gstrtpbuffer.html) uses Debian's shared GStreamer libraries with plugin discovery disabled.
- The shared column sums file lengths for the recursive dependencies reported by `ldd`, deduplicated by resolved path. All rows exclude the system `libc6` package, including the loader. The Rust rows include `libgcc_s`. PJMEDIA includes `libuuid`. GStreamer includes GLib, GObject, libgstrtp and their linked dependencies.
- For a system that already has some of these shared libraries, use the executable column plus only the libraries you would ship. These on-disk counts exclude build tools, distribution packaging and runtime plugins. Application size, memory use, latency and CPU cost require separate measurements.
