# Rust Opus in rtp-engine

The default `opus` feature uses [opus1 0.3.0](https://github.com/RealEffect/opus1/tree/13eee3ecfd9fc9b6932a4d10a72f1d24d0140627). The optional `opus-libopus` feature selects reference libopus 1.6.1. CI checks that default builds exclude C Opus and tests cross-decoding separately.

## Linked size

On macOS arm64 with stable Rust 1.100.1 the stripped Opus over SRTP example was 1,396,608 bytes with opus1 and 1,054,576 bytes with libopus. Both decoded 20 frames over loopback. This is a linked demo, not an app download. Run from the repository root.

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

## Generated speech

Apple M4 Max, mono 48 kHz, 20 ms packets, complexity 10, voice signal, 10% expected loss and in-band recovery enabled. Each run used one synthesized English voice with 100 warmup and 1,000 measured frames. Times in microseconds are medians across three runs per backend in alternating order. Timing excludes analysis and allocation counting.

| Target kbps | Backend | Encode median / p95 | Decode median / p95 | Actual kbps | Mode | SI-SDR dB |
| ---: | --- | ---: | ---: | ---: | --- | ---: |
| 16 | libopus | 102.9 / 114.5 | 11.0 / 12.4 | 16.16 | hybrid | 6.80 |
| 16 | opus1 | 59.8 / 65.0 | 6.4 / 8.0 | 16.04 | hybrid | 6.83 |
| 24 | libopus | 132.1 / 147.0 | 7.9 / 9.0 | 22.80 | SILK | 7.00 |
| 24 | opus1 | 75.2 / 81.0 | 5.3 / 6.3 | 22.82 | SILK | 7.00 |
| 32 | libopus | 142.4 / 159.5 | 13.6 / 15.3 | 31.67 | hybrid | 7.08 |
| 32 | opus1 | 84.8 / 90.2 | 8.7 / 10.2 | 31.72 | hybrid | 7.06 |

The Rust encoder and decoder made zero observed Rust allocations after warmup at all three rates in the counting run. This excludes initialization, packet loss and mode switches. The counter cannot observe C heap activity. Both encoders signaled redundancy in 874 packets at 24 and 32 kbps and zero at 16 kbps. SI-SDR is an aligned waveform measure. Real devices, burst loss and listening tests are still important.

Run from this directory. Omit the file for generated harmonics or supply your own raw little-endian signed 16-bit mono 48 kHz speech. The probe repeats short clips. Use the same input for both backends.

```sh
cargo run --locked --release --features native -- voice.pcm
cargo run --locked --release --features reference -- voice.pcm
cargo run --locked --release --features native,count -- voice.pcm
cargo run --locked --release --features reference,count -- voice.pcm
cargo test --manifest-path ../../Cargo.toml --locked --no-default-features \
  --features opus,opus-libopus --test opus_native
```

Before changing the default, measure app builds on each target, check sustained CPU and memory on physical devices, and test live SIP and WebRTC calls with multiple speakers and burst loss.

## Dependency review, December 26, 2026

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
