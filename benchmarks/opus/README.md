# Opus backend comparison

The default Rust backend removes the C build step for Opus. It used more space and CPU in these macOS arm64 tests on an Apple M4 Max with Rust 1.100.1, libopus 1.6.1 and opus-pure 0.2.7.

## Linked size

Each stripped executable sent and decoded 20 encrypted frames on loopback. These numbers include the runtime, RTP, SRTP and the selected codec. App downloads depend on the rest of the app, platform and packaging.

| Release optimization | libopus bytes | Rust bytes | Difference |
| --- | ---: | ---: | ---: |
| Speed (3) | 1,257,552 | 1,465,296 | +16.5% |
| Size (s) | 1,054,656 | 1,184,032 | +12.3% |

Run from the repository root. Setting just `opus-pure` to `opt-level="z"` in the size build brought the Rust executable to 1,174,768 bytes.

```sh
for opt in 3 s; do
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

The probe used a single synthesized English voice, mono 48 kHz, complexity 10, expected loss 10%, 100 warmup frames and 1,000 measured 20 ms frames without drops. Times in microseconds are the median of three runs per backend, alternating order. The timing excludes signal analysis and allocation counting.

| Target kbps | Backend | Encode median / p95 | Decode median / p95 | Actual kbps | Mode | SI-SDR dB |
| ---: | --- | ---: | ---: | ---: | --- | ---: |
| 16 | libopus | 102.3 / 114.2 | 11.1 / 12.5 | 16.16 | hybrid | 6.80 |
| 16 | Rust | 109.0 / 111.9 | 12.9 / 14.3 | 16.11 | hybrid | 6.76 |
| 24 | libopus | 128.0 / 142.1 | 7.7 / 8.7 | 22.80 | SILK | 7.00 |
| 24 | Rust | 152.0 / 156.9 | 13.5 / 14.8 | 23.02 | hybrid | 6.80 |
| 32 | libopus | 139.5 / 155.6 | 13.3 / 14.9 | 31.67 | hybrid | 7.08 |
| 32 | Rust | 154.8 / 160.4 | 15.6 / 16.8 | 31.30 | hybrid | 7.06 |

Adaptive mode selection differed at 24 kbps. Both encoders signaled redundancy in 874 of 1,000 packets at 24 and 32 kbps and zero at 16 kbps. The separate interop test drops a frame and compares recovery against ordinary concealment in both directions. SI-SDR compares aligned waveforms (307 samples of measured offset here). It cannot establish listener preference or quality on a lossy call.

The counting build observed 8,000 Rust allocations or reallocations per 1,000 encode/decode pairs with opus-pure and zero with libopus. The counter excludes C allocations. It measures allocation traffic, not peak memory or leaks.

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

## Scratch-buffer experiment

Run `./compare.sh voice.pcm` here with Python 3 and `patch` installed. Omit the filename for generated harmonics. The script copies opus-pure 0.2.7 into a temporary directory, applies [the experiment](reuse.patch), counts allocations and compares length-prefixed encoded packets byte for byte. It leaves the Cargo registry, engine dependency and lockfiles untouched. The upstream [license](opus-pure-LICENSE) applies to the codec source in the patch.

On the speech input above, all 3,000 measured packets matched. After warmup the patched codec made zero Rust allocations across the counting runs. The patch borrows SILK input slices and keeps small encoder checkpoints and CELT band arrays on the stack. Larger range buffers retain a heap fallback. Check stack usage on mobile and cover mode changes and loss before adopting this patch. Normal `opus` builds still use the published crate.

## Dependency review, 2026-12-26

The locked [opus-pure 0.2.7](https://crates.io/crates/opus-pure/0.2.7) archive matched the SHA-256 checksum in Cargo.lock, `2da4787754eb8715b77c17af519b5de1e1c37d8fdb009c5aac8ae4c14da8fa79`. Its recorded [source revision](https://github.com/stephenberry/opus-pure/tree/0f95a52a7d8704fc2d7edfbe52e5f7fcf46e5bcd) has no runtime dependencies. Retain its BSD-3-Clause license and upstream notices in downstream distributions. The library uses platform-specific unsafe SIMD code. Rust and a small dependency tree alone do not establish safety.

The OSV query for this version and the engine lockfile audit against RustSec revision `bc59f0e1a3b483937cc168f612e1fee83e0216ec` returned no known vulnerabilities. The engine also has an unrelated [maintenance warning for chrono](https://rustsec.org/advisories/RUSTSEC-2026-0543.html) in recording filename generation. These checks cover published advisories and provenance. They are not an independent security audit.

Our integration uses raw Opus packets, mono signed 16-bit PCM and serial encoding. It limits decoded duration to 120 ms. Keep the adjacent-packet recovery test, encrypted burst-loss test and mixed-backend tests when updating. Run both native x86 and ARM jobs because SIMD dispatch differs. Test loss with real calls before release, particularly CELT concealment where upstream documents differences from the reference.

For upstream review, propose the SILK input borrows separately from CELT scratch space and range-coder checkpoints. Compare packet bytes across rates, complexity levels and mode transitions, measure stack high-water marks on constrained threads and count allocations during loss separately. The allocation result above covers steady speech only. This repository carries an experiment, not an upstream fork.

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

The opus-rs, rusty-opus and opus-pure probes all compiled on Rust 1.89. The faster opus1 requires 1.98, and its standalone probe was 26.7% larger than the opus-pure probe. Treat it as a candidate for clients with newer toolchains. Confirm size, energy, packet loss and listening quality on real devices before switching.
