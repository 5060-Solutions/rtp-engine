"""Compare each default codec against crates.io before timing in random order."""
import argparse
import hashlib
import json
import os
import platform
import random
import statistics
import subprocess
import sys

CASES = {
    "pcmu": 262144, "pcma": 262144,
    "g722": 4096, "g729": 768, "g729-dtx": 1536, "opus": 384,
    "pcmu-srtp": 65536, "pcma-srtp": 65536, "g722-srtp": 4096,
    "g729-srtp": 768, "opus-srtp": 384,
    "h264": 16384, "vp8": 65536, "opus-5": 384, "opus-0": 768,
}
BUILDS = ("baseline", "current", "reuse")


def probe(build, case, count, allocations=False):
    binary = "./probe-" + build + ("-count" if allocations else "")
    return subprocess.check_output([binary, case, str(count)])


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--quick", action="store_true")
    p.add_argument("--raw", action="store_true")
    p.add_argument("--batches", type=int, default=31)
    args = p.parse_args()
    if args.batches < 1:
        p.error("--batches must be positive")
    cpu = min(os.sched_getaffinity(0))
    os.sched_setaffinity(0, {cpu})
    rng = random.Random(5060)
    results = {}
    for case, frames in CASES.items():
        # Explicit complexity changes the encoded signal. Only compare
        # owned and reused storage at the same setting in the new crate.
        builds = BUILDS[1:] if case in ("opus-5", "opus-0") else BUILDS
        ref = probe(builds[0], case, 0)
        if not ref:
            raise ValueError(f"{case} has no reference output")
        alloc = {}
        for build in builds:
            if probe(build, case, 0) != ref:
                raise ValueError(f"{case} differs from {builds[0]} for {build}")
            alloc[build] = int(probe(build, case, 1024, True))
        durations = {build: [] for build in builds}
        n = max(128, frames//8) if args.quick else frames
        for _ in range(3 if args.quick else args.batches):
            for build in rng.sample(builds, len(builds)):
                durations[build].append(int(probe(build, case, n)))
        results[case] = dict(sha256=hashlib.sha256(ref).hexdigest(),
                             frames=n, elapsed_ns=durations, rust_allocs_per_1024=alloc)
        print(case, *[f"{b} {statistics.median(t)/n:.2f} ns, {alloc[b]/1024:.3f} alloc"
                      for b, t in durations.items()], file=sys.stderr, flush=True)
    if args.raw:
        version = subprocess.check_output(["rustc", "-V"], text=True).strip()
        print(json.dumps(dict(machine=platform.machine(), cpu=cpu, rustc=version,
                              results=results), indent=2))


if __name__ == "__main__":
    main()
