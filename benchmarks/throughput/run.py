"""Compare the two native executables on one Linux CPU using identical input."""

import json
import os
import platform
import random
import struct
import subprocess
import sys

RING = 64
CASES = [
    ("send", 160, 2_000_000), ("parse", 160, 4_000_000),
    ("send", 1200, 1_000_000), ("parse", 1200, 4_000_000),
    ("voice", 160, 150_000),
]


def ulaw(s):
    magnitude = min(32767, abs(s) + 132)
    exponent = magnitude.bit_length() - 8
    return (~((128 if s < 0 else 0) | exponent << 4 |
              ((magnitude >> (exponent + 3)) & 15))) & 255


def pcm(code):
    x = code ^ 255
    sample = (((x & 15) * 8 + 132) << ((x >> 4) & 7)) - 132
    return -sample if x & 128 else sample


def fixture(mode, size):
    """Independent expected bytes, with sequence and timestamp rollover."""
    rng = random.Random(5060)
    data, expected = bytearray(), bytearray()
    for i in range(RING):
        pt, step = (0, 160) if size == 160 else (96, 3000)
        header = struct.pack("!BBHII", 128, pt | (128 if i % 16 == 0 else 0),
                             (65504 + i) & 65535, (0xfffff000 + i * step) & 0xffffffff,
                             0x12345678)
        if mode == "voice":
            samples = [rng.randrange(-8192, 8192) * 4 for _ in range(160)]
            data.extend(struct.pack("<160h", *samples))
            payload = bytes(ulaw(s) for s in samples)
        else:
            payload = rng.randbytes(size)
            data.extend(header + payload)
        expected.extend(header + payload)
        if mode != "send":
            expected.extend(header + payload)
        if mode == "voice":
            expected.extend(struct.pack("<160h", *map(pcm, payload)))
    return data, expected


def invoke(name, mode, size, n, data):
    program = "pjmedia" if name.startswith("pjmedia") else "rust"
    case = "owned" if name == "pjmedia-owned" else mode
    args = [f"./throughput-{program}", case, str(size), str(n)]
    if name == "rust-reuse":
        args.append("reuse")
    return subprocess.check_output(args, input=data, timeout=30)


def compare(mode, size, count, repeats):
    data, expected = fixture(mode, size)
    names = ["rust", "rust-reuse", "pjmedia"]
    if mode == "send":
        names.append("pjmedia-owned")
    for name in names:
        actual = invoke(name, mode, size, 0, data)
        if actual != expected:
            mismatch = next((i for i, (a, b) in enumerate(zip(actual, expected)) if a != b),
                            min(len(actual), len(expected)))
            raise RuntimeError(f"{mode} {name} disagreed at byte {mismatch}: "
                               f"{actual[mismatch:mismatch+4].hex()} vs {expected[mismatch:mismatch+4].hex()}")
    samples = {name: [] for name in names}
    for r in range(repeats):
        order = names[r % len(names):] + names[:r % len(names)]
        if (r // len(names)) % 2:
            order.reverse()
        sums = set()
        for name in order:
            ns, checksum = map(int, invoke(name, mode, size, count, data).split())
            sums.add(checksum)
            samples[name].append(ns / count)
        if len(sums) != 1:
            raise RuntimeError(f"Different checksums in {mode} {size} batch {r}: {sums}")
    for name in names:
        costs = sorted(samples[name])
        median = costs[len(costs) // 2]
        p95 = costs[(95 * len(costs) - 1) // 100]
        print(f"{mode:<7}{size:>5}  {name:<16}{median:10.2f}{p95:10.2f}{1000/median:12.2f}", flush=True)
    return dict(mode=mode, size=size, iterations=count, ns_per_op=samples)


if __name__ == "__main__":
    if sys.byteorder != "little":
        sys.exit("The PCM test requires a little-endian target.")
    cpu = min(os.sched_getaffinity(0))
    os.sched_setaffinity(0, {cpu})
    repeats = 3 if "--quick" in sys.argv else 31
    print(platform.machine(), "CPU", cpu, f"{repeats} runs per case, 1/8 warmup per run")
    for args in (("rustc", "-V"), ("cc", "-dumpfullversion"), ("pkg-config", "--modversion", "libpjproject")):
        print(subprocess.check_output(args, text=True).strip())
    print(f"{'Case':<7}{'Bytes':>5}  {'Program':<16}{'p50 ns':>10}{'p95 ns':>10}{'million/s':>12}")
    results = [compare(*case, repeats) for case in CASES]
    if "--raw" in sys.argv:
        print(json.dumps(results))
