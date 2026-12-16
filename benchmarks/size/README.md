# RTP size comparison

To measure the cost of constructing an RTP packet, these programs build **the same packet**. To show what a working piece of a call costs, a second test builds and runs four rtp-engine examples.

From the repository root, run the [measurement script](../../scripts/measure-size.sh) on a machine with Docker and a Linux container runtime.

```sh
./scripts/measure-size.sh
```

The first build downloads dependencies and compiles PJPROJECT. The final run uses only loopback networking. The report prints compiler and library versions, checks every output byte, runs all four examples and lists linked libraries for each executable. The script uses the host architecture by default. To repeat the ARM64 build on a different host, use `DOCKER_DEFAULT_PLATFORM=linux/arm64` with Docker's ARM64 emulation enabled.

## One packet

Each probe reads 160 already encoded PCMU bytes from stdin and writes the serialized packet to stdout. [measure.py](measure.py) supplies the byte sequence 0 through 159 and checks it against the original data prefixed with `80 00 00 2a 00 00 1f 40 00 00 00 07`. That is RTP version 2, payload type 0, sequence 42, timestamp 8,000 and SSRC 7. No codecs, audio devices, SIP stack, network or encryption are necessary for this task.

| Probe and source | Stripped executable | Linked libraries | Total bytes |
| --- | ---: | ---: | ---: |
| [C host calling Rust](host.c), static libgcc | 67,768 | 0 | 67,768 |
| [PJMEDIA 2.18](pjmedia.c), default or static libgcc | 67,992 | 67,736 | 135,728 |
| [C host calling Rust](host.c), default linking | 67,672 | 133,768 | 201,440 |
| [rtp-engine 0.2.1](packet.rs) | 267,032 | 133,768 | 400,800 |
| [GStreamer 1.26.2](gstreamer.c) | 67,648 | 5,213,928 | 5,281,576 |

### What changes in a native application?

[host.rs](host.rs) exports one C-callable function from a Rust static archive. It receives runtime fields by value and uses `RtpHeader::write_packet` to build the header. [host.c](host.c) performs the same two writes as [pjmedia.c](pjmedia.c). Rust and C are compiled separately, with no cross-language LTO. The linked executable uses the system’s C startup and stdio.

[host.sh](host.sh) builds the same host twice. By default the executable links `libgcc_s.so.1` (133,768 bytes here). `-static-libgcc` links the needed compiler support into the executable, mostly within unused ELF alignment space. It adds about 16 KiB of initialized sections and removes the shared-library dependency. The same flag leaves the PJMEDIA probe unchanged. The PJMEDIA build still links `libuuid`. If libgcc is already on the target, counting the entire shared file as additional storage overstates the incremental cost.

The static-runtime measurement describes this Linux host. Swift, Kotlin, other native hosts and other linkers each have their own startup and packaging costs. The standalone Rust CLI keeps the ordinary Rust standard library and I/O in both the experimental binary and its matching control.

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

## Why is the standalone Rust CLI larger?

A finished tool and the extra bytes added to an existing application answer different questions. The [Rust control](control.rs) and [C control](control.c) keep the same I/O as their respective probes but substitute a fixed header. Both must produce the same 172 reference bytes as the libraries.

| Program | Standalone bytes including linked libraries¹ | Executable text + data | Change in text + data |
| --- | ---: | ---: | ---: |
| Rust I/O control | 400,800 | 258,933 | — |
| Rust with rtp-engine | 400,800 | 259,233 | +300 |
| C I/O control | 67,600 | 2,636 | — |
| C with PJMEDIA | 135,728 | 16,144 | +13,508 |
| C with Rust, default linking | 201,440 | 4,182 | +1,546 |
| C with Rust, static libgcc | 67,768 | 20,255 | +17,619 |

¹ The system glibc baseline is excluded throughout. The Rust control already includes the linked parts of Rust's standard library in the executable and 133,768 bytes of shared `libgcc_s`. The C control uses glibc for stdio. PJMEDIA also brings in 67,736 bytes of `libuuid`. That starting point accounts for most of the standalone difference.

The last column subtracts the matching control's GNU `size` text and initialized data sections. ELF alignment can absorb a small change without changing the file length at all. The fixed header and link-time optimization allow substantial constant folding. These deltas apply only to this one operation. Adding a library to a real app also depends on the code already linked and the features used. The [performance benchmark](../throughput) varies headers and payloads at runtime.
