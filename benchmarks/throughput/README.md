# RTP performance on one CPU

How much time does the media library itself spend on a packet? These [Rust](rtp.rs) and [PJMEDIA](rtp.c) programs process the same 64-frame ring, including sequence and timestamp rollover. The [runner](run.py) checks complete output against an independent reference before timing either program.

```sh
./scripts/measure-performance.sh         # 31 paired batches per case
./scripts/measure-performance.sh --raw   # also print every measurement as JSON
./scripts/measure-performance.sh --quick # three batches for a sanity check
```

## Measurements

The table pools [three runs of 31 batches](results.json) on an Apple M4 Max running Linux ARM64 in Docker Desktop. Each number is time per operation averaged over one batch, then summarized across 93 batches. Lower times are better. The final column is the reciprocal of the median. For the voice case one operation includes both endpoints.

| Work per operation | Implementation | Median ns | p95 ns | Million ops/s |
| --- | --- | ---: | ---: | ---: |
| Build 160-byte payload | rtp-engine | 30.82 | 44.07 | 32.45 |
| | PJMEDIA, reusable buffer | 8.90 | 14.92 | 112.41 |
| | PJMEDIA, fresh buffer | 11.77 | 18.35 | 84.95 |
| Parse 160-byte payload | rtp-engine | 17.07 | 21.89 | 58.59 |
| | PJMEDIA | 4.10 | 5.15 | 244.03 |
| Build 1,200-byte payload | rtp-engine | 38.92 | 49.69 | 25.69 |
| | PJMEDIA, reusable buffer | 26.27 | 37.69 | 38.06 |
| | PJMEDIA, fresh buffer | 28.85 | 36.19 | 34.67 |
| Parse 1,200-byte payload | rtp-engine | 17.08 | 20.50 | 58.56 |
| | PJMEDIA | 4.09 | 4.85 | 244.67 |
| G.711 μ-law encode → RTP → parse → decode | rtp-engine | 424.81 | 524.29 | 2.35 |
| | PJMEDIA | 117.33 | 148.95 | 8.52 |

On this host PJMEDIA completed all five tasks faster. For 20 ms voice at 50 frames per second, the median difference is **15.4 µs of processing per second** in this loop. Use a full call test for network latency, scheduling, device buffers, encryption, jitter handling or service capacity. The 1,200-byte case measures RTP copying and parsing only. Video compression is outside this test.

## What the comparison measures

- **Build.** Sequence numbers, timestamps and markers change at runtime. Inputs already contain the encoded payload. Both paths produce one contiguous datagram, including the payload. [PJMEDIA](https://docs.pjsip.org/en/latest/api/generated/pjmedia/group/group__PJMED__RTP.html) returns a header pointer. We copy it and the payload, testing both a reusable destination and a fresh `malloc`/`free` pair. In rtp-engine 0.2.0, `RtpPacket::to_bytes` allocates a header vector and grows it for the payload. The input packets are reused.
- **Parse.** Both implementations borrow the payload. `parse_rtp` returns a decoded Rust header, including the fields for CSRC and extensions. `pjmedia_rtp_decode_rtp` returns pointers into the datagram. Both loops consume sequence, timestamp, SSRC, payload type, marker, payload length and edge bytes. The corpus contains ordinary 12-byte headers.
- **Voice.** Both start with the same synthetic 160 PCM samples on the 14-bit grid supported by PJMEDIA's lookup table. Both encode PCMU, assemble a packet, parse it and decode to signed 16-bit PCM. Rust uses the crate's scalar G.711 codec and returned datagram. C uses the PJMEDIA lookup tables and reusable datagram. Codec input and output buffers are reused. This compares the shipped implementations and their APIs. Other codecs have different costs.
- **Checks.** The runner compares all bytes of each validation packet, reconstructed header and payload for parse, and every decoded sample for voice. Timed loops use compiler barriers on buffers and an accumulated checksum compared across implementations. Initialization, process startup, fixture generation and file I/O stay outside the timed loops.
- **Timing.** Each child inherits affinity to one Linux virtual CPU. Implementations run sequentially with rotating order. Every batch warms up for one eighth of its iteration count, then measures elapsed monotonic time. Batches contain 2 million short sends, 1 million large sends, 4 million parses or 150,000 voice cycles. p95 is the nearest-rank percentile of batch averages. Host load, processor frequency and VM scheduling can move absolute numbers.
- **Build.** Rust 1.100.1 and GCC 14.2.0, optimization level 3, no cross-module LTO. Rust uses one codegen unit and panic abort. PJPROJECT 2.18 is compiled from the pinned source used by the [size probes](../size). The size probes optimize for size in a separate build.
