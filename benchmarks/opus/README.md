# Rust Opus in rtp-engine

The default `opus` feature pins [the kodecs-opus FEC fork](https://github.com/5060-Solutions/kodecs/tree/4c05ef74b99bcf33efda8a9a8131beadabf8b0b1/kodecs-opus). The optional `opus-libopus` feature selects reference libopus 1.6.1. The safe Rust requirement covers the default Opus codec and its adapter. It does not cover the reference build, device drivers or the rest of the application.

## Secure RTP comparison, December 26, 2026

The fork keeps upstream FEC and its follow-up fix (#685 and #711), with our encoder controls and packet duration helper. The measurements below used the earlier revision 5c1b353. Its normal and build dependency trees are empty. Preserve the [BSD license and notices](https://github.com/5060-Solutions/kodecs/blob/4c05ef74b99bcf33efda8a9a8131beadabf8b0b1/kodecs-opus/LICENSE) when distributing binaries. The git revision is for evaluation. A crates.io release needs a registry version with these changes. Versions 0.3.3 and 0.4.0 include unsafe generated code.

The probe drives two StreamCore endpoints in memory with SRTP and 60 ms fixed jitter buffering. It uses the same 48 kHz mono speech, 32 kbps, complexity 10 and 10% expected loss for both versions. The receiver only uses a following packet already queued at playout. No extra waiting is introduced. Each run warms 100 frames and counts the next 1,000. Times are medians of three alternating release run medians on an Apple M4 Max. Allocation instrumentation was active in both runs. Send includes encoding and protection. Ingest authenticates, decrypts and buffers. Playout includes decoding. No socket, device or audio processing costs are included.

| Build | Loss | Send µs | Ingest µs | Playout µs | Allocations and reallocations per 1,000 ticks |
| --- | ---: | ---: | ---: | ---: | ---: |
| 41912b8 Opura, owned playout | 0% | 241.0 | 0.29 | 24.9 | 8,000 |
| FEC fork, reusable playout | 0% | 172.0 | 0.21 | 17.5 | 0 |
| 41912b8 Opura, owned playout | every tenth | 241.3 | 0.29 | 24.8 | 7,900 |
| FEC fork, reusable playout | every tenth | 172.0 | 0.21 | 17.5 | 0 |

In the original clean run, 5,000 allocations came from sending, 1,000 from ingest and 2,000 from owned playout. The new path combines the codec change with a two-slot encoded payload cache and caller-owned PCM storage. Different packet sizes, bursts or the owned playout API can still allocate. The stripped headless example measured 1,101,120 bytes. This does not predict app download size.

Run from this directory with at least two seconds of little-endian signed 16-bit mono PCM at 48 kHz.

```sh
cargo run --release --locked --features native,stream,count --bin stream-probe -- voice.pcm
```

The comparison used the original playout(now) at 41912b8 in place of playout_into and checked that the first event was a frame with 960 samples. The standalone codec test counted 874 redundancy flags per 1,000 measured frames at 24 and 32 kbps and none at 16 kbps for this input. A flag is not evidence of recovery. The mixed-backend test compares recovered audio with concealment and decodes the carrier again.

## Historical Opura selection, December 26, 2026

Opura forbids unsafe code in its manifest and uses no build script or dependencies. CI compiles its library directly with `-F unsafe-code` because Cargo caps dependency lints. The adapter forbids unsafe code too. The archive SHA-256 was `06d03801685d383d92351626f5fa7349547776be1c6ac29a63741a9e60a4fe4c`. All 161 compared files matched the recorded Git commit, mapping Cargo.toml.orig to Cargo.toml and excluding Cargo-generated metadata, manifest and lockfile. OSV returned no advisories for this version. These checks do not establish security or long-term maintenance. Preserve LICENSE and THIRD_PARTY_NOTICES.md when distributing binaries.

Compiler diagnostics flagged unsafe Rust in all five original candidates below and in mousiki 0.2.1. Source inspection also found unsafe code in soundkit-opus 0.14.0 and ruopus 0.2.0. The safe public encoder in kodecs-opus 0.3.0 lacked our loss and FEC controls. Both opura and oxideav-opus 0.1.3 (registry disabled) exchanged 3,000 packets each way with libopus and produced 960 samples for 300 simulated losses. At 32 kbps the isolated oxideav probe counted 3,288,603 allocations or reallocations per 1,000 pairs. Opura counted 5,000. Opura also passed the engine's mixed-codec tests, including recovery distinct from concealment at 24 and 32 kbps.

One release run using the speech workload below measured the following medians. The separate counting run observed five allocations or reallocations per pair at each rate. This remains an optimization target. Compare multiple runs on devices before release.

| Target kbps | Encode µs | Decode µs | Actual kbps | Mode | SI-SDR dB |
| ---: | ---: | ---: | ---: | --- | ---: |
| 16 | 165.3 | 20.8 | 15.97 | hybrid | 6.84 |
| 24 | 223.5 | 13.7 | 22.85 | SILK | 7.01 |
| 32 | 248.4 | 25.3 | 31.83 | hybrid | 7.07 |

## Historical linked size

On macOS arm64 with stable Rust 1.100.1 the stripped Opus over SRTP example was 1,232,416 bytes with opura, 1,396,608 bytes with opus1 and 1,054,576 bytes with libopus. Both decoded 20 frames over loopback. This is a linked demo, not an app download. Run from the repository root.

```sh
for opt in s; do
  for backend in opus-libopus opus; do
    CARGO_PROFILE_RELEASE_STRIP=true CARGO_PROFILE_RELEASE_OPT_LEVEL=$opt \
    CARGO_PROFILE_RELEASE_LTO=thin CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1 \
    cargo build --release --locked --no-default-features \
      --features stream,$backend --example headless || exit 1
    wc -c target/release/examples/headless
    target/release/examples/headless
  done
done
```

## Historical comparison with opus1

Apple M4 Max, mono 48 kHz, 20 ms packets, complexity 10, voice signal, 10% expected loss and in-band recovery enabled. Each run used one synthesized English voice with 100 warmup and 1,000 measured frames. Times in microseconds are medians across three runs per backend in alternating order. Timing excludes analysis and allocation counting.

| Target kbps | Backend | Encode median / p95 | Decode median / p95 | Actual kbps | Mode | SI-SDR dB |
| ---: | --- | ---: | ---: | ---: | --- | ---: |
| 16 | libopus | 102.9 / 114.5 | 11.0 / 12.4 | 16.16 | hybrid | 6.80 |
| 16 | opus1 | 59.8 / 65.0 | 6.4 / 8.0 | 16.04 | hybrid | 6.83 |
| 24 | libopus | 132.1 / 147.0 | 7.9 / 9.0 | 22.80 | SILK | 7.00 |
| 24 | opus1 | 75.2 / 81.0 | 5.3 / 6.3 | 22.82 | SILK | 7.00 |
| 32 | libopus | 142.4 / 159.5 | 13.6 / 15.3 | 31.67 | hybrid | 7.08 |
| 32 | opus1 | 84.8 / 90.2 | 8.7 / 10.2 | 31.72 | hybrid | 7.06 |

The opus1 encoder and decoder made zero observed Rust allocations after warmup at all three rates in the counting run. This excludes initialization, packet loss and mode switches. The counter cannot observe C heap activity. Both encoders signaled redundancy in 874 packets at 24 and 32 kbps and zero at 16 kbps. SI-SDR is an aligned waveform measure. Real devices, burst loss and listening tests are still important.

Run the current Rust and reference benchmarks from this directory. Omit the file for generated harmonics or supply your own raw little-endian signed 16-bit mono 48 kHz speech. The probe repeats short clips. Use the same input for both backends.

```sh
cargo run --locked --release --features native -- voice.pcm
cargo run --locked --release --features reference -- voice.pcm
cargo run --locked --release --features native,count -- voice.pcm
cargo run --locked --release --features reference,count -- voice.pcm
cargo test --manifest-path ../../Cargo.toml --locked --no-default-features \
  --features opus,opus-libopus --test opus_native
```

Before changing the default, measure app builds on each target, check sustained CPU and memory on physical devices, and test live SIP and WebRTC calls with multiple speakers and burst loss.

## Historical opus1 dependency review, December 26, 2026

The locked opus1 archive SHA-256 was `8371789de09e00d6805166461224f024848c1fd155c6df28da8c19eebcc3650d`. All 186 compared files matched the recorded source revision, including the original manifest, Rust source and COPYING. The comparison excluded Cargo-generated metadata, normalized manifest and lockfile. This confirms consistency with the published source, not the trustworthiness of the authors.

Upstream describes a fork of opus-rs 0.1.37 derived from libopus. Preserve [COPYING](https://github.com/RealEffect/opus1/blob/13eee3ecfd9fc9b6932a4d10a72f1d24d0140627/COPYING), including the fdlibm notices, when distributing binaries. The selected std, heap and analysis features use no runtime dependencies or build script. We do not enable neural weights or DRED. The library contains unsafe Rust, including SIMD and initialization code. Keep native ARM and x86 coverage and repeat the interoperability tests on upgrades.

The OSV query for this version and the engine lockfile audit against RustSec revision `bc59f0e1a3b483937cc168f612e1fee83e0216ec` returned no known vulnerabilities. The engine has an unrelated [maintenance warning for chrono](https://rustsec.org/advisories/RUSTSEC-2026-0543.html) in recording filename generation. These checks are not an independent security audit.

## Rust alternatives, December 26, 2026

An exploratory comparison used separate release executables with thin adapters around each crate, the same speech input as above, 48 kHz mono and 20 ms frames. The adapters requested VoIP, voice, complexity 10, in-band FEC and 10% expected loss. Each run warmed up 100 frames and measured 1,000. Times are medians of three run medians on an M4 Max under varying load. Float-only APIs include the cost of conversion to or from signed 16-bit audio. These measurements use stock crates. The one-off adapters are separate from the two-backend reproduction commands above.

| Crate | Encode µs at 16 / 24 / 32 kbps | Decode µs at 32 kbps | Allocations per 1,000 pairs at 32 kbps | Stripped probe bytes |
| --- | ---: | ---: | ---: | ---: |
| [opus-pure 0.2.7](https://github.com/stephenberry/opus-pure) | 112.5 / 157.5 / 159.3 | 16.2 | 8,000 | 989,424 |
| [opus-rs 0.1.42](https://github.com/restsend/opus-rs) | 129.9 / 172.4 / 186.5 | 19.9 | 0 | 1,044,112 |
| [rusty-opus 1.2.3](https://github.com/Remade-With-Rust/rusty-opus) | 165.7 / 169.0 / 169.1 | 17.2 | 0 | 1,078,336 |
| [opus1 0.3.0](https://github.com/RealEffect/opus1) | 59.4 / 76.0 / 85.5 | 9.0 | 0 | 1,253,776 |
| [ropus 0.14.0](https://github.com/0x4D44/ropus) | 162.2 / 225.6 / 246.2 | 21.8 | 437,264 | 1,105,584 |

Each candidate decoded 3,000 libopus 1.6.1 packets and libopus returned 960 samples for each of 3,000 packets from each candidate. Each candidate also produced the requested duration on 300 simulated losses. Duration alone cannot establish successful recovery or perceived quality. A separate temporary opus1 engine build passed the 386 headless checks and the three mixed-backend tests, including the check for redundant audio at 24 and 32 kbps.

The opus-rs, rusty-opus and opus-pure probes all compiled on Rust 1.89. The faster opus1 requires 1.98, and its standalone probe was 26.7% larger than the opus-pure probe.
