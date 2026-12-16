# RTP performance on one CPU

How much time does the media library itself spend on a packet? These [Rust](rtp.rs) and [PJMEDIA](rtp.c) programs process the same 64-frame ring, including sequence and timestamp rollover. The [runner](run.py) checks complete output against an independent reference before timing either program.

```sh
./scripts/measure-performance.sh         # 31 paired batches per case
./scripts/measure-performance.sh --raw   # also print every measurement as JSON
./scripts/measure-performance.sh --quick # three batches for a sanity check
```

## Measurements

The table pools [three runs of 31 batches](results.json) on an Apple M4 Max running Linux ARM64 in Docker Desktop. Each duration is a batch average in nanoseconds per operation. Lower is faster. Run `python3 benchmarks/throughput/summary.py` to regenerate the table and [chart](../../assets/performance.svg) from these samples.

| Work | Implementation | Median ns | p95 ns | Million ops/s |
| --- | --- | ---: | ---: | ---: |
| Build 160 B | rtp-engine, owned | 14.73 | 15.65 | 67.88 |
| Build 160 B | rtp-engine, reused buffer | 4.46 | 4.86 | 224.02 |
| Build 160 B | PJMEDIA | 8.79 | 14.87 | 113.75 |
| Build 160 B | PJMEDIA, fresh allocation | 11.62 | 12.99 | 86.06 |
| Parse 160 B | rtp-engine, owned | 6.37 | 6.80 | 156.89 |
| Parse 160 B | rtp-engine, borrowed | 2.40 | 2.92 | 417.34 |
| Parse 160 B | PJMEDIA | 4.09 | 4.90 | 244.45 |
| Build 1,200 B | rtp-engine, owned | 31.02 | 32.78 | 32.24 |
| Build 1,200 B | rtp-engine, reused buffer | 18.50 | 25.23 | 54.04 |
| Build 1,200 B | PJMEDIA | 23.25 | 30.31 | 43.01 |
| Build 1,200 B | PJMEDIA, fresh allocation | 28.61 | 30.83 | 34.95 |
| Parse 1,200 B | rtp-engine, owned | 6.41 | 6.54 | 156.09 |
| Parse 1,200 B | rtp-engine, borrowed | 2.38 | 2.57 | 421.04 |
| Parse 1,200 B | PJMEDIA | 4.09 | 4.23 | 244.40 |
| PCMU round trip | rtp-engine, owned | 39.98 | 42.69 | 25.01 |
| PCMU round trip | rtp-engine, borrowed | 33.78 | 35.43 | 29.60 |
| PCMU round trip | PJMEDIA | 108.56 | 111.80 | 9.21 |

At 50 frames per second, a stream doing both encode and decode spends about 1.69 µs per second in the measured Rust loop using a caller-provided buffer and 5.43 µs per second in the C loop. The timing excludes encryption, sockets, jitter buffering and device I/O. It cannot predict mouth-to-ear latency or total simultaneous call capacity.

### What changed since 0.2.0?

The [previous measurements](results-0.2.0.json) used the owned Rust API. One 20 ms PCMU frame went from 424.81 ns to 39.98 ns with that API. A segment search per sample became a count of leading zeros. Batch conversion lets the compiler optimize the entire slice. Tests compare all 65,536 signed inputs and all 256 codes for each G.711 law to the old implementation.

For the short packet, returning a fresh Rust datagram still takes longer than C with a fresh allocation (14.73 ns versus 11.62 ns). Using the borrowed writer and view removes the need to allocate or own a packet in the first place.

## What the comparison measures

- **Build.** Sequence, marker and timestamp change at runtime. Each sender copies an already encoded payload into one contiguous datagram. Rust either serializes an existing `RtpPacket` to a new `Vec` or writes a fixed `RtpHeader` and borrowed payload into reusable storage. [PJMEDIA](https://docs.pjsip.org/en/latest/api/generated/pjmedia/group/group__PJMED__RTP.html) returns a header pointer. The C probe copies the header and payload to reusable storage or to a fresh `malloc` allocation that it frees each time.
- **Parse.** The owned Rust column returns a decoded `RtpHeader` and borrows the payload. `RtpView` and `pjmedia_rtp_decode_rtp` borrow the datagram. All loops consume the sequence, timestamp, SSRC, payload type, marker, payload length and edge bytes. This fixture uses 12-byte headers. Separate correctness tests cover extensions, padding, CSRCs and truncated packets.
- **Voice.** Both start with 160 synthetic PCM samples on the 14-bit grid supported by PJMEDIA’s lookup table. Both encode PCMU, assemble and parse RTP, then decode to signed 16-bit PCM. Both reuse codec buffers. PJMEDIA uses a reusable datagram. The two Rust cases preserve the ownership choices above.
- **Checks.** The runner compares all bytes of each validation packet, reconstructed header and payload for parse, and every decoded sample for voice. Timed loops use compiler barriers on buffers and an accumulated checksum compared across implementations. Initialization, process startup, fixture generation and file I/O stay outside the timed loops.
- **Timing.** Each child inherits affinity to one Linux virtual CPU. Implementations run sequentially with rotating order. Every batch warms up for one eighth of its iteration count, then measures elapsed monotonic time. Batches contain 2 million short sends, 1 million large sends, 4 million parses or 150,000 voice cycles. p95 is the nearest-rank percentile of batch averages. Host load, processor frequency and VM scheduling can move absolute numbers.
- **Build.** Rust 1.100.1 and GCC 14.2.0, optimization level 3, no cross-module LTO. Rust uses one codegen unit and panic abort. PJPROJECT 2.18 is compiled from the pinned source used by the [size probes](../size). The size probes optimize for size in a separate build.
