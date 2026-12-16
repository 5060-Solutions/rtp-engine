# Codec and packet costs

How much CPU time does it take to move a single frame through the engine? This test compares the [published 0.2.1 crate](https://crates.io/crates/rtp-engine/0.2.1) with the same owned APIs in 0.2.2 and with reusable buffers. All three binaries use the same [probe](probe.rs). The [PJMEDIA comparison](../throughput) measures a smaller packet operation and includes an independent C implementation.

![Time per frame on Linux ARM64](../../assets/codecs.svg)

## Measurements

Each timing cell shows the **median / p95** of 93 batch averages on one Linux ARM64 virtual CPU in Docker Desktop on an Apple M4 Max. Lower is faster. The last column gives Rust allocation and reallocation calls per input frame, ordered **0.2.1 / owned / reuse**. A dash means no matching setting in 0.2.1. All [raw samples and output digests](results.json) are included.

<!-- codec-results -->
| Work | 0.2.1 | 0.2.2 owned | 0.2.2 reuse | Allocations per frame |
| --- | ---: | ---: | ---: | ---: |
| G.711 μ-law | 63.78 ns / 74.60 ns | 55.38 ns / 63.88 ns | 41.60 ns / 47.10 ns | 4 / 2 / 0 |
| G.711 A-law | 70.04 ns / 72.54 ns | 62.00 ns / 76.35 ns | 47.01 ns / 58.94 ns | 4 / 2 / 0 |
| G.722 | 14.34 µs / 15.61 µs | 9.63 µs / 10.52 µs | 9.60 µs / 10.29 µs | 9 / 2 / 0 |
| G.729 | 51.32 µs / 56.71 µs | 49.10 µs / 55.33 µs | 49.44 µs / 55.42 µs | 5 / 2 / 0 |
| G.729 with DTX | 25.48 µs / 27.82 µs | 23.38 µs / 26.61 µs | 23.66 µs / 25.73 µs | 2.195 / 0.547 / 0 |
| Opus | 154.82 µs / 169.13 µs | 154.40 µs / 172.28 µs | 153.46 µs / 170.32 µs | 5 / 2 / 0 |
| G.711 μ-law + SRTP | 627.53 ns / 720.90 ns | 619.55 ns / 683.66 ns | 598.03 ns / 672.14 ns | 4 / 2 / 0 |
| G.711 A-law + SRTP | 632.95 ns / 737.09 ns | 620.41 ns / 669.43 ns | 595.90 ns / 679.92 ns | 4 / 2 / 0 |
| G.722 + SRTP | 14.85 µs / 15.50 µs | 10.16 µs / 10.77 µs | 10.10 µs / 11.41 µs | 9 / 2 / 0 |
| G.729 + SRTP | 51.96 µs / 58.96 µs | 49.75 µs / 55.41 µs | 50.37 µs / 58.58 µs | 5 / 2 / 0 |
| Opus + SRTP | 155.61 µs / 166.17 µs | 155.37 µs / 166.90 µs | 154.85 µs / 172.37 µs | 5 / 2 / 0 |
| H.264 | 3.19 µs / 3.39 µs | 477.09 ns / 528.78 ns | 391.90 ns / 432.87 ns | 6.781 / 6.781 / 0 |
| VP8 | 261.49 ns / 337.18 ns | 271.22 ns / 349.26 ns | 214.73 ns / 267.68 ns | 5.781 / 5.781 / 0 |
| Opus level 5 | — | 109.22 µs / 118.96 µs | 108.74 µs / 123.40 µs | — / 2 / 0 |
| Opus level 0 | — | 47.36 µs / 53.85 µs | 47.32 µs / 52.47 µs | — / 2 / 0 |
<!-- /codec-results -->

- G.722 took about one third less time in both plain and protected runs. H.264 saw the largest change from the start-code scan. With VP8, the owned API was about 4% slower and the reusable path about 18% faster than 0.2.1 in this run.
- Default Opus is dominated by compression. A difference under 1% is too small to claim a reliable speedup here. Levels 5 and 0 change how much work libopus does and can change the sound. The release does not lower the default.
- Allocation counts come from separate instrumented builds using `stats_alloc`, over 1,024 frames after warm-up. They include reallocations through Rust’s global allocator. They exclude native allocations internal to libopus and anything outside the measured loop. A larger payload or the first frame on a new stream can still grow a buffer.
- A batch percentile describes timing variation between batches. It cannot establish individual callback deadlines, audio quality, network capacity or call latency. The host ran other workloads during this test. Compare variants within one row. Subtracting separate rows cannot isolate encryption cost.

## What runs

**Audio.** Each iteration feeds one 20 ms mono frame into `StreamCore::packetize` or `packetize_into`. The receiving side authenticates and decrypts in place for SRTP, parses the borrowed `RtpView` and decodes the payload. The loop includes sender state, encoding and serialization. It excludes the jitter buffer, playout, acoustic processing, device callbacks, signaling and sockets. A 128-frame synthetic ring contains modulated tones and deterministic noise. For Annex B, 96 of every 128 frames are silence. The divisor includes suppressed frames.

**Video.** Packetize one simulated H.264 Annex B access unit or raw VP8 picture, then serialize every RTP packet into a caller-owned buffer with `RtpPacket::write_to`. The payload budget is 1,150 bytes. Each picture spans 4,096 bytes, except every 32nd at 32,768 bytes. These are synthetic packetization inputs. There is no camera, compression, SRTP, decoder or presentation in the video numbers. See the [FFmpeg loopbacks](../../tests/ffmpeg_interop.rs) for decoded-picture tests.

**Correctness.** Before each timing series the [runner](run.py) compares three passes through the same 128-frame ring byte for byte. Audio checks include packet count, marker, relative sequence and timestamp, encoded payload and decoded samples. Video compares serialized packets with the random initial VP8 PictureID normalized. Separate Opus complexity settings are checked only against the same setting. The [summary](summary.py) verifies matching clear and SRTP output hashes. These are regression checks against a published build. The engine also has independent G.722 FFmpeg and G.729 reference tests.

## Reproduce

Run from the repository root with Docker. The [Dockerfile](../size/Dockerfile) pins the Rust 1.100.1 image. Cargo uses [the probe lockfile](Cargo.lock), optimization level 3, one codegen unit, panic abort and LTO off. Each timed process warms up on 384 frames. The runner pins the process to one available virtual CPU and shuffles the programs within each batch using seed 5060. A new container uses the host architecture by default.

```sh
./scripts/measure-codecs.sh --quick
./scripts/measure-codecs.sh --batches 93 --raw > /tmp/rtp-codecs.json
python3 benchmarks/codecs/summary.py
```

To replace this reference run, review the new JSON, copy it to `benchmarks/codecs/results.json` and run `python3 benchmarks/codecs/summary.py --write`. Review the hardware description and interpretation alongside the two generated tables and SVG.
